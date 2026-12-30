//! The session's half of keyboard input: writing the presses the viewer did
//! not bind.
//!
//! **What a key means is decided by the viewer that received it.** The viewer
//! (`koshi-client`) holds the keymap, the input mode and any sequence being
//! typed. A binding the viewer resolves reaches the session as the command it
//! stands for, submitted like any other command. The presses the viewer does
//! not bind in one read of its terminal reach this module as one list of key
//! events, and go to the pane in one write. Nothing here consults a
//! keymap. A raw chord that reaches the session
//! belongs to no attached viewer and is dropped before this module sees it.
//!
//! Text the outer terminal pastes routes here too
//! (`Server::handle_host_paste_with_input_sequence`): input for the same pane, delivered as one
//! block, and no character of it fires a binding.
//!
//! **A chord becomes bytes here, not at the viewer.** Which bytes a pane
//! expects depends on the cursor-key mode that pane's terminal engine is in,
//! read at the instant of the write: a program that turns
//! application-cursor-keys on gets `ESC O A` for the very next `<Up>`.
//!
//! **A press reaches only a pane the client can see.** A focused pane the tab
//! draws no content for — suppressed for want of space, or hidden behind a
//! fullscreen pane — takes nothing. The pane a
//! press may reach is the one `Server::find_typed_pane` names; when it names
//! none, the press is dropped.
//!
//! **A press reaches only the pane the client's screen showed.** Each key,
//! paste and key-fired command carries the
//! `input_pane_moved_by_others_count` of the newest frame the viewer wrote
//! to its terminal before it read the input's first byte. When another client,
//! the CLI or a pane's exit moved the client's input to another pane after
//! that frame, the count the session holds is higher, and the press reaches
//! no pane
//! (`Server::is_input_stale`). Example: the client's frame with count `0`
//! shows pane 3 focused. Another client closes pane 3, and the count becomes
//! `1`. The `l` typed against the frame with count `0` is dropped, and the
//! first key tagged `1` reaches pane 4. A first attach starts the count at
//! `0`. An attach after a lost connection continues the count of the frame
//! its viewer's screen still shows, plus `1` when that frame's typed pane is
//! not the pane that takes the input (`Server::subscribe`).

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use crate::server::Server;
use koshi_core::ids::{ClientId, PaneId};
use koshi_core::key::KeyInput;
use koshi_input::keyboard::encode_key_input;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::protocol::MAX_INPUT_AGE_DURATION;
use koshi_layout::content::find_content_rect;

/// The longest time a client waits for the frame that names an input the
/// session took from it.
const INPUT_REPORT_DELAY_DURATION: Duration = Duration::from_secs(1);

impl Server {
    /// React to input reaching `pane_id`'s child from `client_id`: drop the
    /// client's highlight in that pane, then return the client's view to live
    /// output.
    ///
    /// Three paths call it: keystrokes ([`Server::handle_key_inputs`]), pasted
    /// text ([`Server::handle_host_paste_with_input_sequence`]), and a `core:write-to-pane` write.
    /// A forwarded mouse report drops the highlight itself and does not call
    /// this.
    pub(crate) fn handle_input_reached_pane(&mut self, client_id: ClientId, pane_id: PaneId) {
        self.clear_selection_on_pane_input(client_id, pane_id);
        self.snap_view_to_bottom_on_input(client_id, pane_id);
    }

    /// Return this client's scrollback view of `pane_id` to the newest line.
    ///
    /// Moves the view only when the `scroll-on-input` setting is on and
    /// `pane_id`'s terminal engine is on the primary screen. A pane on the
    /// alternate screen, a pane with no terminal engine, and a view already at
    /// the newest line all move nothing.
    fn snap_view_to_bottom_on_input(&mut self, client_id: ClientId, pane_id: PaneId) {
        if self.client_config.scrollback.should_scroll_to_input
            && self
                .terminal_engine_by_pane_id
                .get(&pane_id)
                .is_some_and(|terminal_engine| {
                    terminal_engine
                        .get_terminal_state()
                        .is_primary_screen_active()
                })
        {
            self.scroll_to_bottom(client_id, pane_id);
        }
    }

    /// Write text the client's outer terminal pasted into the pane the client
    /// is typing into — the OS paste key, arriving as one block instead of a
    /// burst of keys. No character of it fires a keybinding: a pasted `Tab`
    /// lands in the shell instead of switching tabs.
    ///
    /// The pane reads it the way a terminal pastes: wrapped in bracketed-paste
    /// markers when the pane turned that mode on, raw bytes otherwise, line
    /// breaks as the byte the Enter key sends.
    ///
    /// Nothing is written when `pasted_text` is empty, when the client's lock mode
    /// does not pass input to the pane
    /// (`LockMode::should_pass_unbound_input_to_pane`), or when
    /// `Server::find_typed_pane` names no pane. A write marks the pane for the
    /// other clients' frames (`Server::record_client_input_in_pane`), clears
    /// the client's highlight in that pane and returns the client's view to
    /// live output.
    /// Handle one paste with the client's one-based input number, when the
    /// viewer numbered it.
    pub(crate) fn handle_host_paste_with_input_sequence(
        &mut self,
        client_id: ClientId,
        pasted_text: &str,
        input_sequence: Option<NonZeroU64>,
    ) {
        if pasted_text.is_empty() {
            return;
        }
        let can_pass_unbound_input_to_pane = self
            .get_session_for_client(client_id)
            .and_then(|session| session.clients.get_client_by_id(client_id))
            .is_some_and(|attached_client| {
                attached_client
                    .get_lock_mode()
                    .should_pass_unbound_input_to_pane()
            });
        if !can_pass_unbound_input_to_pane {
            return;
        }
        let Some(pane_id) = self.find_typed_pane(client_id) else {
            return;
        };
        let is_bracketed_paste_enabled =
            self.terminal_engine_by_pane_id
                .get(&pane_id)
                .is_some_and(|terminal_engine| {
                    terminal_engine
                        .get_terminal_state()
                        .is_bracketed_paste_enabled()
                });
        let paste_output_bytes =
            crate::runtime::clipboard::build_paste_bytes(pasted_text, is_bracketed_paste_enabled);
        if let Some(taken_at) = self.write_timed_pane_input(pane_id, &paste_output_bytes) {
            self.record_client_input_in_pane(client_id, pane_id);
            if let Some(input_sequence) = input_sequence {
                self.record_numbered_inputs_taken(client_id, pane_id, [input_sequence], taken_at);
            }
            self.record_pane_typist(client_id, pane_id);
            self.record_pane_operator(client_id, pane_id);
            self.handle_input_reached_pane(client_id, pane_id);
        }
    }

    /// The pane a keystroke from `client_id` types into: the pane that takes
    /// its input ([`Client::get_active_focused_pane_id`]), when that pane can
    /// take a keystroke at all.
    ///
    /// Yields `None` for an unknown client, a client with no such pane, and a
    /// pane the session no longer holds.
    ///
    /// The pane takes the keystroke when it has a content rect
    /// ([`find_content_rect`], the rect the renderer fills) in the solve this
    /// client draws it with: the client's solve of the floating pane it
    /// focuses ([`Session::compute_client_floating_pane_solve`]), or else the
    /// tab's solve for this client's layout mode
    /// ([`Session::compute_client_solve`]). A pane suppressed for want of
    /// space, or hidden behind a pane this client has zoomed, yields `None`:
    /// shrink the terminal until the focused pane is suppressed, type `l`, and
    /// the shell inside it stays untouched.
    /// Another client's zoom never silences this client's keys.
    ///
    /// [`Session::compute_client_floating_pane_solve`]: koshi_session::session::state::Session::compute_client_floating_pane_solve
    /// [`Session::compute_client_solve`]: koshi_session::session::state::Session::compute_client_solve
    /// [`Client::get_active_focused_pane_id`]: koshi_session::client::Client::get_active_focused_pane_id
    pub(crate) fn find_typed_pane(&self, client_id: ClientId) -> Option<PaneId> {
        let session = self.get_session_for_client(client_id)?;
        let attached_client = session.clients.get_client_by_id(client_id)?;
        let pane_id = attached_client.get_active_focused_pane_id()?;
        session.panes.get_pane_record_by_id(pane_id)?;
        if let Some(floating_pane_id) = attached_client.get_focused_floating_pane_id() {
            let floating_pane_solve =
                session.compute_client_floating_pane_solve(attached_client, floating_pane_id)?;
            return find_content_rect(floating_pane_solve, pane_id).map(|_| pane_id);
        }

        let tab_id = attached_client.get_active_tab_id();
        let client_solve = session.compute_client_solve(attached_client, tab_id)?;
        find_content_rect(&client_solve, pane_id).map(|_| pane_id)
    }

    /// Take the input that request `request_id` of `client_id` carries, typed at
    /// `typed_at` on this machine's uptime clock, whose reading now is
    /// `session_uptime`. Returns whether the session handles the input.
    ///
    /// - An input typed at most [`MAX_INPUT_AGE_DURATION`] ago is taken:
    ///   `request_id` becomes the client's last taken input. The client's next
    ///   frame names it, and with no frame until
    ///   [`INPUT_REPORT_DELAY_DURATION`] after `current_time`, one goes for it.
    /// - An older input, and an input whose age is not known because either
    ///   time is `None`, is refused, and the client's next frame says so
    ///   ([`Client::refuse_input`](koshi_session::client::Client::refuse_input)).
    /// - Every input after a refusal is dropped until the client answers the
    ///   refusal, and so is an input of a client no session holds.
    /// - An input whose `request_id` is not above the last taken one is dropped:
    ///   an ended connection brought it before.
    ///
    /// Example: Enter typed one second before the lid closes arrives when the
    /// laptop wakes, 10 minutes later. The session refuses it, and the pane
    /// gets no byte.
    pub(crate) fn take_client_input(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        typed_at: Option<MachineUptime>,
        session_uptime: Option<MachineUptime>,
        current_time: Instant,
    ) -> bool {
        let Some(client) = self.get_client_mut(client_id) else {
            return false;
        };
        if client.is_refusing_input() || request_id <= client.get_last_taken_request_id() {
            return false;
        }
        let is_recent = match (typed_at, session_uptime) {
            (Some(typed_at), Some(session_uptime)) => {
                let input_age_ms = session_uptime
                    .get_millis()
                    .saturating_sub(typed_at.get_millis());
                Duration::from_millis(input_age_ms) <= MAX_INPUT_AGE_DURATION
            }
            _ => false,
        };
        if !is_recent {
            client.refuse_input();
            self.allow_client_frame_now(client_id);
            return false;
        }
        client.set_last_taken_request_id(request_id);
        for frame_subscription in &mut self.subscriptions {
            if frame_subscription.client_id == client_id {
                frame_subscription
                    .input_report_due_at
                    .get_or_insert(current_time + INPUT_REPORT_DELAY_DURATION);
            }
        }
        true
    }

    /// Whether input that `client_id` typed against a frame carrying
    /// `painted_input_pane_moved_by_others_count` is stale: the count is below
    /// the client's own
    /// ([`Client::get_input_pane_moved_by_others_count`](koshi_session::client::Client::get_input_pane_moved_by_others_count)).
    /// `false` for a client no session holds.
    pub(crate) fn is_input_stale(
        &self,
        client_id: ClientId,
        painted_input_pane_moved_by_others_count: u64,
    ) -> bool {
        self.get_session_for_client(client_id)
            .and_then(|session| session.clients.get_client_by_id(client_id))
            .is_some_and(|attached_client| {
                painted_input_pane_moved_by_others_count
                    < attached_client.get_input_pane_moved_by_others_count()
            })
    }

    /// Drop a key or paste request of `client_id` typed against a frame
    /// carrying `painted_input_pane_moved_by_others_count` when it is stale
    /// ([`is_input_stale`](Self::is_input_stale)): add one to the client's
    /// dropped request count
    /// ([`Client::record_dropped_input_request`](koshi_session::client::Client::record_dropped_input_request)),
    /// which its next frame carries. Returns whether the request was dropped.
    pub(crate) fn drop_stale_input(
        &mut self,
        client_id: ClientId,
        painted_input_pane_moved_by_others_count: u64,
    ) -> bool {
        if !self.is_input_stale(client_id, painted_input_pane_moved_by_others_count) {
            return false;
        }
        if let Some(attached_client) = self.get_client_mut(client_id) {
            attached_client.record_dropped_input_request();
        }
        true
    }

    /// Write the keys the viewer did not bind, from one read of its terminal,
    /// to the pane it is typing into: each key encoded for that pane's
    /// keyboard flags and cursor-key mode at this instant, all of them in one
    /// write, oldest first. `é` then `-` write `C3 A9 2D` in one write.
    ///
    /// Nothing is written when `Server::find_typed_pane` names no pane. A key
    /// the pane asked not to receive, such as a key release into a pane that
    /// pushed no flag, adds no bytes, and nothing is written when no key adds
    /// any. A pane with no terminal engine encodes with no keyboard flags and
    /// application cursor keys off. A write the backend refuses, such as one
    /// past the pane's queued input limit, writes none of the keys and leaves
    /// the client's view as it is. A write marks the pane for the other
    /// clients' frames (`Server::record_client_input_in_pane`), clears the
    /// client's highlight in that pane and returns the client's view to live
    /// output.
    pub fn handle_key_inputs(&mut self, client_id: ClientId, key_inputs: &[KeyInput]) {
        let Some(pane_id) = self.find_typed_pane(client_id) else {
            return;
        };
        let (keyboard_flags, is_application_cursor_keys_enabled) = self
            .terminal_engine_by_pane_id
            .get(&pane_id)
            .map_or((0, false), |terminal_engine| {
                let terminal_state = terminal_engine.get_terminal_state();
                (
                    terminal_state.get_keyboard_flags(),
                    terminal_state.is_application_cursor_keys_enabled(),
                )
            });
        let mut encoded_key_input_bytes = Vec::new();
        let mut taken_input_sequences = Vec::new();
        for key_input in key_inputs {
            let encoded_key_bytes = encode_key_input(
                key_input,
                keyboard_flags,
                is_application_cursor_keys_enabled,
                self.config.terminal.extended_keys_mode,
            );
            if encoded_key_bytes.is_empty() {
                continue;
            }
            encoded_key_input_bytes.extend(encoded_key_bytes);
            if let Some(input_sequence) = key_input.input_sequence {
                taken_input_sequences.push(input_sequence);
            }
        }
        if encoded_key_input_bytes.is_empty() {
            return;
        }
        if let Some(taken_at) = self.write_timed_pane_input(pane_id, &encoded_key_input_bytes) {
            self.record_client_input_in_pane(client_id, pane_id);
            if !taken_input_sequences.is_empty() {
                self.record_numbered_inputs_taken(
                    client_id,
                    pane_id,
                    taken_input_sequences,
                    taken_at,
                );
            }
            self.record_pane_typist(client_id, pane_id);
            self.record_pane_operator(client_id, pane_id);
            self.handle_input_reached_pane(client_id, pane_id);
        }
    }
}

#[cfg(test)]
mod tests;
