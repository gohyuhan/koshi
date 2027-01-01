//! PTY output handling: the dispatcher's entry point for child output bytes.
//!
//! Each chunk a pane's turn takes from its
//! [`PaneOutputQueue`](crate::runtime::pty_inbox::PaneOutputQueue) holds the
//! raw bytes that pane's child wrote. [`Server::handle_pty_output`] routes
//! them into that pane's
//! [`TerminalEngine`] — updating its
//! grid, cursor, and modes — writes the engine's device-query replies
//! (answers to DA/DSR/DECRQM: escape sequences the child sends to ask "what
//! terminal are you" / "what's your status" / "is this mode on") back into
//! the pane's PTY, and marks the view changed of every subscriber whose
//! client shows the pane, and of every client of a floating pane's session
//! when the pane's display title changes. The program facts the engine read
//! (shell markers, bells, desktop notifications and program status reports)
//! become command lifecycle events, program status records and pane attention
//! events in byte order
//! (`Server::apply_program_facts`), and the `OSC 52` clipboard copies the
//! engine read go to the clients that focus the pane. Bytes for a pane with no
//! engine are dropped without touching any state.

use std::time::{Instant, SystemTime};

use koshi_core::ids::PaneId;
use koshi_observability::repeated_warning::LOG_WINDOW_DURATION;
use koshi_terminal::engine::{TerminalAdvance, TerminalEngine};
use koshi_terminal::graphics::GraphicsError;

use crate::server::Server;

#[derive(Clone, Copy)]
struct TerminalAdvanceStateBefore {
    pushed_line_count: u64,
    retained_line_count: usize,
    active_screen: koshi_terminal::state::Screen,
    graphics_event_count: usize,
    dropped_graphics_error_count: usize,
    title_change_count: u64,
    working_directory_change_count: u64,
}

impl TerminalAdvanceStateBefore {
    fn capture_terminal_advance_state(terminal_engine: &TerminalEngine) -> Self {
        let scrollback_state = terminal_engine.get_terminal_state().get_scrollback();
        Self {
            pushed_line_count: scrollback_state.get_total_pushed_line_count(),
            retained_line_count: scrollback_state.get_retained_line_count(),
            active_screen: terminal_engine.get_terminal_state().get_active_screen(),
            graphics_event_count: terminal_engine.list_graphics_events().count(),
            dropped_graphics_error_count: terminal_engine.get_dropped_graphics_error_count(),
            title_change_count: terminal_engine.get_title_change_count(),
            working_directory_change_count: terminal_engine.get_working_directory_change_count(),
        }
    }
}

impl Server {
    /// Feed one chunk of child output into `pane_id`'s terminal engine, write
    /// any device-query replies the chunk produced back into the pane's PTY,
    /// and mark the view changed of every subscriber whose client shows the
    /// pane (`mark_views_showing_pane`).
    ///
    /// Before the chunk is read, the engine takes the cell size of the tab
    /// that holds `pane_id`
    /// ([`Session::get_tab_cell_size`](koshi_session::session::state::Session::get_tab_cell_size)),
    /// or the session's floating cell size when `pane_id` is a floating pane
    /// ([`Session::get_floating_cell_size`](koshi_session::session::state::Session::get_floating_cell_size)).
    /// With no such cell size, the engine keeps its own.
    ///
    /// The engine's next timed renders are recorded after it reads the chunk
    /// (`Server::refresh_pane_render_deadlines`). A chunk whose bytes reach no
    /// parser, as while the engine holds output under synchronized output
    /// (`CSI ? 2026 h`), does nothing more: no reply is written, nothing is
    /// published, and no view is marked.
    ///
    /// A `pane_id` with no engine is ignored: no engine is touched, nothing is
    /// published, and no view is marked. A reply write that fails is dropped,
    /// and the querying child gets no answer. The first such failure inside
    /// each [`LOG_WINDOW_DURATION`] is logged at warn level. Every graphics
    /// error the chunk completed is logged at warn level with its typed reason.
    /// A graphics error dropped by the bounded queue is logged as a typed
    /// queue-full error with its count.
    ///
    /// Lines this chunk scrolls off the top feed the scrollback. Every client
    /// whose view of this pane is held is then re-anchored by that many lines,
    /// clamped to the lines still retained, and keeps showing the same text
    /// while live output accumulates below. A highlight whose every line this
    /// chunk erased (`CSI 3 J`) or evicted past the scrollback cap is dropped
    /// before that re-anchor.
    ///
    /// A chunk that leaves the pane on a different screen (primary or
    /// alternate) than it started on drops every client's highlight in it.
    ///
    /// The engine reads the chunk at `read_instant`, the instant the chunk was
    /// read, and the engine's next timed renders count from the instant this
    /// call starts. The chunk's program facts become events
    /// (`Server::apply_program_facts`): a fact read at `read_instant` takes
    /// `read_at`, the wall time of the same moment, and a fact that
    /// synchronized output held since an earlier chunk takes that chunk's read
    /// time.
    ///
    /// Each `OSC 52` copy the engine read
    /// ([`TerminalEngine::take_clipboard_copies`]) goes, in order, to the
    /// client that takes a copy for `pane_id` (the pane's operator, or, with
    /// no operator, its session's one attached client) as a host write. A pane
    /// with several attached clients and no operator sends the copy to none of
    /// them.
    ///
    /// A chunk that changes a pane's OSC title or its folder also marks the
    /// view changed of every subscriber whose frame names the pane outside the
    /// pane itself (`Server::mark_views_naming_pane`). Example: `cd /tmp` in a
    /// floating shell that one client minimized gives that client a frame with
    /// the new title `/tmp`, and `cd /tmp` in the pane a client has focused in
    /// a tab it does not view gives it a frame with the new tab.
    pub fn handle_pty_output(
        &mut self,
        pane_id: PaneId,
        output_bytes: &[u8],
        read_at: SystemTime,
        read_instant: Instant,
    ) {
        let terminal_cell_size = self.session_by_id.values().find_map(|session| {
            if let Some(tab) = session.find_tab_by_pane_id(pane_id) {
                return session.get_tab_cell_size(tab.get_tab_id());
            }
            if session.floating_set.has_pane(pane_id) {
                return session.get_floating_cell_size();
            }
            None
        });
        let Some(terminal_engine) = self.terminal_engine_by_pane_id.get_mut(&pane_id) else {
            return;
        };
        if let Some(terminal_cell_size) = terminal_cell_size {
            terminal_engine.set_cell_size(terminal_cell_size);
        }
        if self.next_port_scan_deadline.is_some() {
            self.port_hints.read_pane_output(pane_id, output_bytes);
        }
        let terminal_advance_state_before =
            TerminalAdvanceStateBefore::capture_terminal_advance_state(terminal_engine);
        let terminal_advance = terminal_engine.process_pty_output_at(output_bytes, read_instant);
        self.refresh_pane_render_deadlines(pane_id, Instant::now());
        let Some(terminal_advance) = terminal_advance else {
            return;
        };
        self.finish_terminal_advance(
            pane_id,
            terminal_advance_state_before,
            terminal_advance,
            read_at,
            read_instant,
        );
    }

    /// End `pane_id`'s synchronized-output hold when it is due at
    /// `current_time`, and handle the output it released as
    /// [`handle_pty_output`](Self::handle_pty_output) handles a chunk. Each
    /// released program fact takes the read time of the chunk that brought its
    /// bytes, counted back from `current_time` and the wall time of this
    /// call. A pane with no engine, or with no hold due, changes nothing.
    pub(in crate::runtime) fn expire_synchronized_output(
        &mut self,
        pane_id: PaneId,
        current_time: Instant,
    ) {
        let Some(terminal_engine) = self.terminal_engine_by_pane_id.get_mut(&pane_id) else {
            return;
        };
        let terminal_advance_state_before =
            TerminalAdvanceStateBefore::capture_terminal_advance_state(terminal_engine);
        let Some(terminal_advance) = terminal_engine.expire_synchronized_output(current_time)
        else {
            return;
        };
        self.finish_terminal_advance(
            pane_id,
            terminal_advance_state_before,
            terminal_advance,
            SystemTime::now(),
            current_time,
        );
    }

    /// Handle what one terminal advance of `pane_id` produced, against
    /// `terminal_advance_state_before`: log its graphics errors, write its
    /// device-query replies back into the pane, clear the pane's selections
    /// when the active screen changed, re-anchor held views when the
    /// scrollback gained or lost lines, apply its program facts against
    /// `reference_read_at` and `reference_read_instant`, the wall time and the
    /// instant of one moment, and publish their events
    /// (`Server::apply_program_facts`), send its clipboard copies, mark the
    /// views changed of every client of the session when the pane's OSC
    /// title or folder changed, and mark the views showing the pane
    /// changed.
    fn finish_terminal_advance(
        &mut self,
        pane_id: PaneId,
        terminal_advance_state_before: TerminalAdvanceStateBefore,
        terminal_advance: TerminalAdvance,
        reference_read_at: SystemTime,
        reference_read_instant: Instant,
    ) {
        let TerminalAdvance {
            device_query_replies: reply_bytes,
            program_facts,
        } = terminal_advance;
        let Some(terminal_engine) = self.terminal_engine_by_pane_id.get_mut(&pane_id) else {
            return;
        };
        let clipboard_copies = terminal_engine.take_clipboard_copies();
        let clipboard_reads = terminal_engine.take_clipboard_reads();
        for graphics_error in terminal_engine
            .list_graphics_events()
            .skip(terminal_advance_state_before.graphics_event_count)
            .filter_map(|event| event.as_ref().err())
        {
            tracing::warn!(%pane_id, %graphics_error, "a graphics event in a pane's output failed");
        }
        let dropped_graphics_error_count = terminal_engine
            .get_dropped_graphics_error_count()
            .saturating_sub(terminal_advance_state_before.dropped_graphics_error_count);
        if dropped_graphics_error_count != 0 {
            let graphics_error = GraphicsError::QueueFull {
                dropped_event_count: dropped_graphics_error_count,
            };
            tracing::warn!(%pane_id, %graphics_error, "image placement errors were dropped");
        }
        let scrollback_after = terminal_engine.get_terminal_state().get_scrollback();
        let retained_line_count_after = scrollback_after.get_retained_line_count();
        let pushed_line_count = (scrollback_after.get_total_pushed_line_count()
            - terminal_advance_state_before.pushed_line_count)
            as usize;
        let active_screen_after = terminal_engine.get_terminal_state().get_active_screen();
        // A new name, a new OSC 7 folder.
        let is_label_reported_changed = terminal_advance_state_before.title_change_count
            != terminal_engine.get_title_change_count()
            || terminal_advance_state_before.working_directory_change_count
                != terminal_engine.get_working_directory_change_count();

        if !reply_bytes.is_empty() {
            if let Err(write_error) = self
                .get_pty_backend()
                .write_pane_input(pane_id, &reply_bytes)
            {
                if self
                    .device_reply_failure_warning
                    .record_warning_if_due(Instant::now())
                {
                    tracing::warn!(
                        %pane_id,
                        %write_error,
                        reply_byte_count = reply_bytes.len(),
                        "the answer to a pane's device query could not be written; \
                         the next failures inside {LOG_WINDOW_DURATION:?} are not logged"
                    );
                }
            }
        }
        if terminal_advance_state_before.active_screen != active_screen_after {
            self.clear_pane_selections(pane_id);
        }
        // Held views move only when history gained lines (offsets rise) or
        // shrank under an erase (offsets reclamp). A chunk that touches no
        // history skips the client walk. A highlight whose every line the chunk
        // erased or evicted is dropped before the walk.
        if pushed_line_count > 0
            || retained_line_count_after < terminal_advance_state_before.retained_line_count
        {
            self.drop_evicted_selections(pane_id);
            self.anchor_held_views(pane_id, pushed_line_count, retained_line_count_after);
        }
        if !program_facts.is_empty() {
            let program_fact_events = self.apply_program_facts(
                pane_id,
                program_facts,
                reference_read_at,
                reference_read_instant,
            );
            self.publish_events(&program_fact_events);
        }
        if !clipboard_copies.is_empty() {
            self.copy_pane_clipboard_to_clients(pane_id, clipboard_copies);
        }
        let mut clipboard_reply_bytes = Vec::new();
        for clipboard_read in clipboard_reads {
            if let Some(reply_bytes) =
                self.read_clipboard_from_pane_output(pane_id, clipboard_read.clipboard_targets)
            {
                clipboard_reply_bytes.extend_from_slice(&reply_bytes);
            }
        }
        if !clipboard_reply_bytes.is_empty() {
            self.write_osc52_read_reply_bytes(pane_id, &clipboard_reply_bytes);
        }
        let is_process_folder_changed =
            self.refresh_process_folder(pane_id, reference_read_instant);
        if is_label_reported_changed || is_process_folder_changed {
            self.mark_views_naming_pane(pane_id);
        }
        self.mark_views_showing_pane(pane_id);
    }
}

#[cfg(test)]
mod tests;
