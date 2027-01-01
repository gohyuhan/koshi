//! The viewer's open session list: opening and closing it, the rows it draws,
//! its keys and its mouse.
//!
//! The list is this viewer's alone. Opening it sends the session nothing. While
//! it is open, the session hears only that this viewer keeps its keys in a
//! local input mode. The attachment gives the list its machines, runs their
//! reads, and carries out the row a person picks
//! ([`Client::take_session_list_choice`]).

use std::sync::Arc;
use std::time::Instant;

use koshi_core::key::{BindingModifierFlags, Key, KeyChord, NamedKey};
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind, ScrollDirection};
use koshi_core::notification::NotificationSeverity;
use koshi_core::text::sanitize_reported_text;
use koshi_renderer::keybinding_hint_popup::format_chord_sequence_text;
use koshi_renderer::session_list::{
    build_session_list_machine_rows, build_session_list_note_rows, find_session_list_layout,
    SessionListContent, SessionListDrawnRow,
};
use koshi_renderer::snapshot::MouseFrame;
use koshi_renderer::{resolve_hit_region, HitRegion};

use crate::mouse::{ClickCount, MouseAction};
use crate::session_list::{MachineReadState, MachineUpdate, SessionList, SessionListEntry};
use crate::Client;

/// What the person picked in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionListChoice {
    /// Go to the session or the tab of this row.
    Open(SessionListEntry),
    /// Start a session on the machine `machine_index` and go to it.
    NewSession {
        /// The machine, `0` for this one.
        machine_index: usize,
    },
}

/// What the list showed of a picked row when the person picked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PickedSessionListRow {
    /// The name of the row's machine, such as `this machine` or `desk`.
    pub(crate) machine_name: String,
    /// The name of the row's session, or `None` for a new session and for a
    /// session the list no longer holds.
    pub(crate) session_name: Option<String>,
    /// The user id that owns the folder of the shared directory advertising
    /// the row's session, as [`ListedSession::owner_user_id`] states, or
    /// `None` for a session of this user's, a session of a saved server and a
    /// new session.
    ///
    /// [`ListedSession::owner_user_id`]: crate::session_list::ListedSession::owner_user_id
    pub(crate) owner_user_id: Option<u32>,
}

/// The open list.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionListPopup {
    /// The list, or `None` until the attachment gives it.
    list: Option<SessionList>,
    /// Whether typed characters go to the filter.
    is_finding: bool,
    /// What the person typed after the find key, also before the list has its
    /// machines.
    filter_text: String,
    /// What the next frame draws.
    content: Arc<SessionListContent>,
    /// The entry the person last saw selected or moved the selection to. An
    /// `Enter` acts on it.
    confirmed_entry: Option<SessionListEntry>,
    /// Whether the person asked for every machine to be read again.
    is_reload_asked: bool,
    /// The entry of the last press on a row.
    pressed_entry: Option<SessionListEntry>,
}

impl Client {
    /// Close the list when it is open, and open it when it is closed. A
    /// viewport with no room for the list opens nothing.
    pub(crate) fn toggle_session_list(&mut self) {
        if self.session_list.is_some() {
            self.close_session_list();
        } else {
            self.open_session_list();
        }
    }

    /// Open the list, with no machine until the attachment gives them.
    pub(crate) fn open_session_list(&mut self) {
        if find_session_list_layout(self.viewport_size).is_none() {
            return;
        }
        self.close_keybinding_hint_popup();
        self.close_floating_pane_tray();
        self.close_notification_center();
        self.close_tooltip();
        self.end_held_mouse_gestures();
        self.pending_key_sequence = None;
        self.session_list = Some(SessionListPopup::default());
    }

    /// Close the list. Does nothing while it is closed.
    pub(crate) fn close_session_list(&mut self) {
        if self.session_list.take().is_some() {
            self.pending_key_sequence = None;
        }
    }

    /// Whether the list is open.
    #[must_use]
    pub(crate) fn is_session_list_open(&self) -> bool {
        self.session_list.is_some()
    }

    /// Whether the open list waits for its machines.
    #[must_use]
    pub(crate) fn needs_session_list_machines(&self) -> bool {
        self.session_list
            .as_ref()
            .is_some_and(|popup| popup.list.is_none())
    }

    /// Give the open list its machines. Does nothing while it is closed.
    pub(crate) fn set_session_list(&mut self, session_list: SessionList) {
        self.edit_session_list(|popup| popup.list = Some(session_list));
        self.confirm_selected_session_list_entry();
    }

    /// Take what a read says about the machine `machine_index`. Does nothing
    /// while the list is closed.
    pub(crate) fn apply_session_list_update(
        &mut self,
        machine_index: usize,
        machine_update: MachineUpdate,
    ) {
        self.edit_session_list(|popup| {
            if let Some(list) = popup.list.as_mut() {
                list.apply_machine_update(machine_index, machine_update);
            }
        });
    }

    /// What the open list shows of `session_list_entry`: its machine's name, and
    /// its session's name and owner. `None` while the list holds no machine of
    /// the entry.
    #[must_use]
    fn find_picked_session_list_row(
        &self,
        session_list_entry: SessionListEntry,
    ) -> Option<PickedSessionListRow> {
        let list = self.session_list.as_ref()?.list.as_ref()?;
        let (machine_index, listed_session) = match session_list_entry {
            SessionListEntry::Session {
                machine_index,
                session_id,
            }
            | SessionListEntry::Tab {
                machine_index,
                session_id,
                ..
            } => (machine_index, list.find_session(machine_index, session_id)),
            SessionListEntry::NewSession { machine_index } => (machine_index, None),
        };
        let machine_name = list.get_machine(machine_index)?.machine_name.clone();
        Some(PickedSessionListRow {
            machine_name,
            session_name: listed_session.map(|session| session.session_name.clone()),
            owner_user_id: listed_session.and_then(|session| session.owner_user_id),
        })
    }

    /// Move the selection one row down when `is_down`, else up. On the last
    /// row that can be selected, and on the first, the rows shown move one row
    /// that way, so the rows past it come into view.
    pub(crate) fn move_session_list_selection(&mut self, is_down: bool) {
        let Some(list) = self
            .session_list
            .as_mut()
            .and_then(|popup| popup.list.as_mut())
        else {
            return;
        };
        let selected_entry = list.find_selected_entry();
        if is_down {
            list.select_next_entry();
        } else {
            list.select_previous_entry();
        }
        if list.find_selected_entry() == selected_entry {
            self.scroll_session_list(is_down, 1);
            return;
        }
        self.edit_session_list(|_| {});
        self.confirm_selected_session_list_entry();
    }

    /// Start the find: the characters typed next filter the rows.
    pub(crate) fn start_session_list_find(&mut self) {
        self.edit_session_list(|popup| popup.is_finding = true);
    }

    /// Ask for every machine to be read again.
    pub(crate) fn ask_session_list_reload(&mut self) {
        if let Some(popup) = self.session_list.as_mut() {
            popup.is_reload_asked = true;
        }
    }

    /// Whether a reload was asked for since the last call.
    pub(crate) fn take_session_list_reload(&mut self) -> bool {
        self.session_list
            .as_mut()
            .is_some_and(|popup| std::mem::take(&mut popup.is_reload_asked))
    }

    /// Pick the selected row, as the person last saw it, and close the list.
    /// A row that is gone since picks nothing and leaves the list open.
    pub(crate) fn open_selected_session_list_row(&mut self) {
        let Some(popup) = self.session_list.as_ref() else {
            return;
        };
        let (Some(list), Some(session_list_entry)) = (popup.list.as_ref(), popup.confirmed_entry)
        else {
            return;
        };
        if !list.has_entry(session_list_entry) {
            self.confirm_selected_session_list_entry();
            return;
        }
        self.choose_session_list_entry(session_list_entry);
    }

    /// Pick `+ new session` of the machine of the selected row, and close the
    /// list. A machine where this user may start none keeps the list open and
    /// says so.
    pub(crate) fn start_session_from_list(&mut self) {
        let Some(list) = self
            .session_list
            .as_ref()
            .and_then(|popup| popup.list.as_ref())
        else {
            return;
        };
        let Some(session_list_entry) = list.find_selected_entry() else {
            return;
        };
        let (SessionListEntry::Session { machine_index, .. }
        | SessionListEntry::Tab { machine_index, .. }
        | SessionListEntry::NewSession { machine_index }) = session_list_entry;
        let Some(machine) = list.get_machine(machine_index) else {
            return;
        };
        if !machine.can_start_session {
            let message_text = if machine.read_state == MachineReadState::Reading {
                format!(
                    "No session was started: {} has not answered yet.",
                    machine.machine_name
                )
            } else {
                format!(
                    "No session was started: this machine cannot start a session on {}.",
                    machine.machine_name
                )
            };
            self.post_core_notification(
                NotificationSeverity::Info,
                &message_text,
                std::num::NonZeroU32::MIN,
                std::time::SystemTime::now(),
            );
            return;
        }
        self.choose_session_list_entry(SessionListEntry::NewSession { machine_index });
    }

    /// Pick `session_list_entry`, an entry the list holds, and close the list.
    fn choose_session_list_entry(&mut self, session_list_entry: SessionListEntry) {
        self.session_list_choice = Some(match session_list_entry {
            SessionListEntry::NewSession { machine_index } => {
                SessionListChoice::NewSession { machine_index }
            }
            SessionListEntry::Session { .. } | SessionListEntry::Tab { .. } => {
                SessionListChoice::Open(session_list_entry)
            }
        });
        // What the list shows of the pick is read before the list goes.
        self.picked_session_list_row = self.find_picked_session_list_row(session_list_entry);
        self.close_session_list();
    }

    /// The row the person picked since the last call, with what the list
    /// showed of it.
    pub(crate) fn take_session_list_choice(
        &mut self,
    ) -> Option<(SessionListChoice, PickedSessionListRow)> {
        let choice = self.session_list_choice.take()?;
        let picked_session_list_row = self.picked_session_list_row.take()?;
        Some((choice, picked_session_list_row))
    }

    /// Take a key while the find runs: a typed character joins the filter,
    /// `Backspace` removes one, and `Esc` clears the filter and ends the find.
    /// Returns `false` for every other key, and while no find runs.
    pub(crate) fn take_session_list_find_key(&mut self, chord: KeyChord) -> bool {
        if !self.is_session_list_finding() {
            return false;
        }
        let command_modifiers = BindingModifierFlags::CTRL
            .union(BindingModifierFlags::ALT)
            .union(BindingModifierFlags::SUPER);
        let is_typed = !chord.modifier_flags.has_shared_modifier(command_modifiers);
        match chord.key {
            Key::Char(character) if is_typed => {
                // A chord holds a typed capital as its small letter and Shift.
                let typed_text = if chord
                    .modifier_flags
                    .has_all_modifiers(BindingModifierFlags::SHIFT)
                {
                    character.to_uppercase().to_string()
                } else {
                    character.to_string()
                };
                self.type_in_session_list_find(&typed_text);
            }
            Key::Named(NamedKey::Space) if is_typed => self.type_in_session_list_find(" "),
            Key::Named(NamedKey::Backspace) => self.edit_session_list(|popup| {
                popup.filter_text.pop();
            }),
            Key::Named(NamedKey::Esc) => self.edit_session_list(|popup| {
                popup.is_finding = false;
                popup.filter_text.clear();
            }),
            _ => return false,
        }
        self.confirm_selected_session_list_entry();
        true
    }

    /// Whether typed characters go to the filter.
    #[must_use]
    pub(crate) fn is_session_list_finding(&self) -> bool {
        self.session_list
            .as_ref()
            .is_some_and(|popup| popup.is_finding)
    }

    /// Add `typed_text`, with its control characters removed, to the filter.
    /// Does nothing while no find runs.
    pub(crate) fn type_in_session_list_find(&mut self, typed_text: &str) {
        let typed_text = sanitize_reported_text(typed_text);
        self.edit_session_list(|popup| {
            if popup.is_finding {
                popup.filter_text.push_str(&typed_text);
            }
        });
        self.confirm_selected_session_list_entry();
    }

    /// Take the selection of the frame the person now sees as the one an
    /// `Enter` acts on.
    pub(crate) fn note_drawn_session_list(&mut self, mouse_frame: &MouseFrame) {
        let Some(popup) = self.session_list.as_mut() else {
            return;
        };
        let drawn_entry = mouse_frame
            .viewer_chrome
            .session_list
            .as_ref()
            .and_then(|content| content.rows.get(content.selected_row_index?))
            .and_then(SessionListDrawnRow::find_session_list_entry);
        if drawn_entry.is_some() {
            popup.confirmed_entry = drawn_entry;
        }
    }

    /// Take the list's selection as the entry an `Enter` acts on.
    fn confirm_selected_session_list_entry(&mut self) {
        if let Some(popup) = self.session_list.as_mut() {
            popup.confirmed_entry = popup
                .list
                .as_ref()
                .and_then(SessionList::find_selected_entry);
        }
    }

    /// What a frame draws of the list, or `None` while it is closed.
    #[must_use]
    pub(crate) fn find_session_list_content(&self) -> Option<Arc<SessionListContent>> {
        self.session_list
            .as_ref()
            .map(|popup| Arc::clone(&popup.content))
    }

    /// Fit the open list to the viewport, and close it when it has no room.
    pub(crate) fn fit_session_list_to_viewport(&mut self) {
        if find_session_list_layout(self.viewport_size).is_none() {
            self.close_session_list();
            return;
        }
        self.edit_session_list(|_| {});
    }

    /// Run `edit_popup` on the open list, then build what it draws again, with
    /// the selected row on the screen.
    fn edit_session_list(&mut self, edit_popup: impl FnOnce(&mut SessionListPopup)) {
        let Some(layout) = find_session_list_layout(self.viewport_size) else {
            return;
        };
        let Some(popup) = self.session_list.as_mut() else {
            return;
        };
        edit_popup(popup);
        if let Some(list) = popup.list.as_mut() {
            if list.get_filter_text() != popup.filter_text {
                list.set_filter_text(popup.filter_text.clone());
            }
        }
        let mut content = build_content(popup, layout.get_text_column_count());
        let body_row_count = usize::from(layout.body_rect.size.row_count);
        let mut first_shown_row_index = popup.content.first_shown_row_index;
        if let Some(selected_row_index) = content.selected_row_index {
            // The rows above the selected one that belong to no other entry,
            // such as its machine's name, come into view with it.
            let block_start_row_index = content.rows[..selected_row_index]
                .iter()
                .rposition(|row| row.find_session_list_entry().is_some())
                .map_or(0, |previous_entry_row_index| previous_entry_row_index + 1);
            first_shown_row_index = first_shown_row_index.min(block_start_row_index);
            first_shown_row_index =
                first_shown_row_index.max((selected_row_index + 1).saturating_sub(body_row_count));
        }
        content.first_shown_row_index =
            first_shown_row_index.min(content.rows.len().saturating_sub(body_row_count));
        popup.content = Arc::new(content);
    }

    /// Move the rows shown `scroll_row_count` rows down when `is_down`, else
    /// up. The selection stays.
    fn scroll_session_list(&mut self, is_down: bool, scroll_row_count: usize) {
        let Some(layout) = find_session_list_layout(self.viewport_size) else {
            return;
        };
        let Some(popup) = self.session_list.as_mut() else {
            return;
        };
        let content = Arc::make_mut(&mut popup.content);
        let last_first_row_index = content
            .rows
            .len()
            .saturating_sub(usize::from(layout.body_rect.size.row_count));
        content.first_shown_row_index = if is_down {
            content
                .first_shown_row_index
                .saturating_add(scroll_row_count)
                .min(last_first_row_index)
        } else {
            content
                .first_shown_row_index
                .saturating_sub(scroll_row_count)
        };
    }

    /// Answer `mouse_input`, read at `read_at`, against `mouse_frame`, the
    /// frame this viewer last painted. Returns the actions to send, always
    /// none, or `None` when the event takes the normal mouse path.
    ///
    /// While the list is closed, returns `None`. While it is open:
    ///
    /// - A wheel step up or down moves the rows shown.
    /// - A left press on `✕` or on the session name closes the list.
    /// - A left press on a row selects it, and a second press on it inside the
    ///   double click time picks it.
    /// - A press elsewhere off the list closes it, and returns `None`.
    /// - Every other event over the list is consumed.
    pub(crate) fn handle_session_list_mouse(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
        read_at: Instant,
    ) -> Option<Vec<MouseAction>> {
        self.session_list.as_ref()?;
        let hit_region = resolve_hit_region(mouse_frame.build_frame_layout(), mouse_input.position);
        let is_on_list = matches!(
            hit_region,
            HitRegion::SessionList | HitRegion::SessionListClose | HitRegion::SessionListRow { .. }
        );
        let scroll_row_count = usize::from(self.client_config.mouse.scroll_line_count);
        match mouse_input.mouse_kind {
            MouseKind::Scroll(ScrollDirection::Up) => {
                self.scroll_session_list(false, scroll_row_count);
            }
            MouseKind::Scroll(ScrollDirection::Down) => {
                self.scroll_session_list(true, scroll_row_count);
            }
            MouseKind::Scroll(ScrollDirection::Left | ScrollDirection::Right) => {}
            MouseKind::Press(MouseButton::Left)
                if matches!(
                    hit_region,
                    HitRegion::SessionListClose | HitRegion::SessionListButton
                ) =>
            {
                self.close_session_list();
            }
            MouseKind::Press(MouseButton::Left) => {
                if let HitRegion::SessionListRow { row_index } = hit_region {
                    self.press_session_list_row(row_index, mouse_frame, read_at);
                } else if !is_on_list {
                    self.close_session_list();
                    return None;
                }
            }
            MouseKind::Press(_) if !is_on_list => {
                self.close_session_list();
                return None;
            }
            MouseKind::Press(_)
            | MouseKind::Release(_)
            | MouseKind::Drag(_)
            | MouseKind::Motion => return is_on_list.then(Vec::new),
        }
        Some(Vec::new())
    }

    /// Select the row the frame draws at `row_index`, or pick it on the second
    /// press of a double click.
    fn press_session_list_row(
        &mut self,
        row_index: usize,
        mouse_frame: &MouseFrame,
        read_at: Instant,
    ) {
        let Some(session_list_entry) = mouse_frame
            .viewer_chrome
            .session_list
            .as_ref()
            .and_then(|content| content.rows.get(row_index))
            .and_then(SessionListDrawnRow::find_session_list_entry)
        else {
            return;
        };
        let is_second_press = self.record_click(MouseButton::Left, read_at) != ClickCount::Single
            && self
                .session_list
                .as_ref()
                .is_some_and(|popup| popup.pressed_entry == Some(session_list_entry));
        let is_listed = self
            .session_list
            .as_ref()
            .and_then(|popup| popup.list.as_ref())
            .is_some_and(|list| list.has_entry(session_list_entry));
        if !is_listed {
            return;
        }
        if is_second_press {
            self.choose_session_list_entry(session_list_entry);
            return;
        }
        self.edit_session_list(|popup| {
            popup.pressed_entry = Some(session_list_entry);
            if let Some(list) = popup.list.as_mut() {
                list.select_entry(session_list_entry);
            }
        });
        self.confirm_selected_session_list_entry();
    }

    /// The words that name how to open the list in a message: `press Alt+o`,
    /// or `click the session name on the tab bar` when no key opens it in
    /// normal mode.
    #[must_use]
    pub(crate) fn describe_session_list_opening(&self) -> String {
        let keymap_hints =
            self.keymap_catalog
                .build_frame_hints(koshi_core::lock::LockMode::Normal, false, false);
        keymap_hints
            .hint_bindings
            .iter()
            .filter(|hint_binding| {
                hint_binding.action_reference.to_string() == "core:toggle-session-list"
            })
            .map(|hint_binding| &hint_binding.key_sequence)
            .min_by_key(|key_sequence| key_sequence.list_chords().len())
            .map_or_else(
                || "click the session name on the tab bar".to_string(),
                |key_sequence| {
                    format!(
                        "press {}",
                        format_chord_sequence_text(key_sequence.list_chords())
                    )
                },
            )
    }
}

/// The rows of `popup` in rows `text_column_count` cells wide, its selected
/// row and its filter. The first shown row is `0`.
fn build_content(popup: &SessionListPopup, text_column_count: u16) -> SessionListContent {
    let mut content = SessionListContent {
        is_finding: popup.is_finding,
        filter_text: popup.filter_text.clone(),
        ..SessionListContent::default()
    };
    let Some(list) = popup.list.as_ref() else {
        return content;
    };
    let selected_entry = list.find_selected_entry();
    let mut machine_note: Option<String> = None;
    for row in list.list_rows() {
        match row {
            crate::session_list::SessionListRow::Machine { machine_index } => {
                if let Some(note_text) = machine_note.take() {
                    content
                        .rows
                        .extend(build_session_list_note_rows(&note_text, text_column_count));
                }
                let Some(machine) = list.get_machine(machine_index) else {
                    continue;
                };
                let state_text = match &machine.read_state {
                    MachineReadState::Reading => "reading…",
                    MachineReadState::Failed { row_text } => row_text,
                    MachineReadState::Answered => "",
                };
                content.rows.extend(build_session_list_machine_rows(
                    &machine.machine_name,
                    state_text,
                    text_column_count,
                ));
                machine_note = match machine.unanswered_session_count {
                    0 if machine.read_state == MachineReadState::Answered
                        && machine.sessions.is_empty() =>
                    {
                        Some("No session runs here.".to_string())
                    }
                    0 => None,
                    1 => Some("1 session did not answer.".to_string()),
                    count => Some(format!("{count} sessions did not answer.")),
                };
            }
            crate::session_list::SessionListRow::Entry(session_list_entry) => {
                let drawn_row = match session_list_entry {
                    SessionListEntry::Session {
                        machine_index,
                        session_id,
                    } => list.find_session(machine_index, session_id).map(|session| {
                        SessionListDrawnRow::Session {
                            session_list_entry,
                            session_name: session.session_name.clone(),
                            tab_count: session.tabs.len(),
                            is_waiting: session.is_waiting,
                            is_shown: list.is_shown_session(machine_index, session_id),
                        }
                    }),
                    SessionListEntry::Tab {
                        machine_index,
                        session_id,
                        tab_id,
                    } => list
                        .find_session(machine_index, session_id)
                        .and_then(|session| {
                            let tab_position =
                                session.tabs.iter().position(|tab| tab.tab_id == tab_id)?;
                            let tab = &session.tabs[tab_position];
                            Some(SessionListDrawnRow::Tab {
                                session_list_entry,
                                tab_number: tab_position + 1,
                                tab_label: tab.tab_label.clone(),
                                pane_folder: tab.pane_folder.clone(),
                                is_waiting: tab.is_waiting,
                            })
                        }),
                    SessionListEntry::NewSession { .. } => {
                        Some(SessionListDrawnRow::NewSession { session_list_entry })
                    }
                };
                let Some(drawn_row) = drawn_row else {
                    continue;
                };
                // A machine's note stands above its new session row.
                if matches!(drawn_row, SessionListDrawnRow::NewSession { .. }) {
                    if let Some(note_text) = machine_note.take() {
                        content
                            .rows
                            .extend(build_session_list_note_rows(&note_text, text_column_count));
                    }
                }
                if selected_entry == Some(session_list_entry) {
                    content.selected_row_index = Some(content.rows.len());
                }
                content.rows.push(drawn_row);
            }
        }
    }
    if let Some(note_text) = machine_note.take() {
        content
            .rows
            .extend(build_session_list_note_rows(&note_text, text_column_count));
    }
    if content.rows.is_empty() {
        content.rows = build_session_list_note_rows("No session matches.", text_column_count);
    }
    content
}
