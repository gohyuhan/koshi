//! Pane attention in the session server: the facts that make a pane wait for
//! a person, and the acts that end the wait (`PaneRecord::attention`).
//!
//! A pane's bell, desktop notification, finished command, or program status
//! record that moves into `blocked`, `done` or `error` raises attention
//! ([`Server::apply_program_facts`]). The signal is dropped when its kind is
//! switched off in `koshi.kdl`, when a finished command ran for less than
//! [`MIN_ATTENTION_COMMAND_SECONDS`], and when a client whose terminal
//! reported focus holds the pane as its active focused pane. A signal on a
//! pane that already waits replaces the pending reason of its kind, adds
//! itself beside the reasons of other kinds, and keeps `raised_at`.
//!
//! The wait ends at the first of four facts. Three come from one client: its
//! own command lands its focus on the pane while the pane it was on still
//! exists ([`Server::clear_attention_on_focus_landing`]), its terminal reports
//! `CSI I` while the pane takes its input
//! ([`Server::handle_terminal_focus_change`]), or its key, paste or mouse
//! report reaches the pane ([`Server::clear_attended_pane_attention`]). Each
//! of the three also marks every program status record of the pane seen. The
//! fourth comes from the program, and removes only the reason it names:
//! `OSC 99 ; i=<id> : p=close` removes the reason that notification set, and
//! a program status record leaving a state removes the reason it raised in
//! that state. The wait ends when no reason is left.
//!
//! A read that raises a reason posts one entry to the session's notification
//! queue, once for each reason kind between two visits. A bell posts no entry
//! ([`Server::post_pane_attention_notification`]).
//!
//! Example: `cargo test` runs for 12 seconds in pane 3 while Alice reads tab
//! 2, and fails with exit code `101`. Pane 3 waits with
//! `CommandFinished { exit_code: Some(101), elapsed_secs: Some(12) }`, and
//! every attached client receives one `PaneAttentionRaised`. Alice switches to
//! the tab, her focus lands on pane 3, and every client receives one
//! `PaneAttentionCleared` naming Alice.

use std::time::{Instant, SystemTime};

use koshi_core::attention::{
    Attention, AttentionReason, AttentionReasonKind, PendingAttentionReason,
    MIN_ATTENTION_COMMAND_SECONDS,
};
use koshi_core::client::TerminalFocus;
use koshi_core::event::{
    Event, PaneAttentionCleared, PaneAttentionRaised, PaneCommandFinished, PaneCommandStarted,
};
use koshi_core::ids::{ClientId, PaneId};
use koshi_core::notification::NotificationSubject;
use koshi_renderer::pane_label::fit_pane_label;
use koshi_terminal::engine::TimedProgramFact;
use koshi_terminal::state::{ProgramFact, ProgramStatusFact};

use crate::runtime::program_status::apply_program_status_fact;
use crate::server::Server;

impl Server {
    /// Apply `program_facts`, the facts one terminal advance of `pane_id` read,
    /// in byte order, and return their events. `reference_read_at` and
    /// `reference_read_instant` are the wall time and the instant of one
    /// moment at or after the read of every fact: a fact read `d` before
    /// `reference_read_instant` was read at `reference_read_at` minus `d`.
    ///
    /// - `CommandStarted` records its read instant as the pane's command
    ///   start, drops the prompt value no client read
    ///   (`Server::clear_prompt_input_sequence`) and gives
    ///   [`Event::PaneCommandStarted`].
    /// - `CommandFinished` takes the command start and gives
    ///   [`Event::PaneCommandFinished`], then raises
    ///   [`AttentionReason::CommandFinished`] with the whole seconds from that
    ///   start to its own read instant. A command start this server does not
    ///   hold gives `elapsed_secs: None`, which raises. Fewer than
    ///   [`MIN_ATTENTION_COMMAND_SECONDS`] raise nothing.
    /// - `Bell` raises [`AttentionReason::Bell`].
    /// - `Notify` raises [`AttentionReason::Notify`], withdrawable by its OSC 99
    ///   id when it has one.
    /// - `NotificationWithdrawn` removes the pending reason whose withdrawable
    ///   id it names. Another id removes nothing.
    /// - `ProgramStatus` changes the pane's program status records and can
    ///   raise or end the wait ([`Self::apply_pane_program_status_fact`]).
    ///
    /// A raise is dropped when `koshi.kdl` switches its kind off
    /// (`AttentionConfig::should_raise_for`), and every raise is dropped when
    /// an attached client whose terminal reported [`TerminalFocus::Focused`]
    /// holds the pane as its active focused pane. A pane that waits for nobody
    /// takes the read time of the raise as `raised_at`. A pane that already
    /// waits keeps its `raised_at`, and the raise replaces the pending reason
    /// of its kind ([`Attention::add_pending_reason`]).
    ///
    /// After the last fact, one event at most reports the change, after every
    /// command event: [`Event::PaneAttentionRaised`] when the pane shows
    /// another reason ([`Attention::get_shown_reason`]) or another
    /// `raised_at` than before, and [`Event::PaneAttentionCleared`] with
    /// `client_id: None` when the pane waited before and waits no more. Then
    /// each reason kind the facts raised that is still pending posts its
    /// reason to the session's notification queue
    /// ([`Self::post_pane_attention_notification`]).
    ///
    /// Example: `C` read at 14:00:00 and `D;101` read at 14:00:12.2 give
    /// `PaneCommandStarted`, then `PaneCommandFinished` and
    /// `PaneAttentionRaised` with
    /// `CommandFinished { exit_code: Some(101), elapsed_secs: Some(12) }`.
    /// `BEL ESC ] 9 ; x ESC \` read 500 times in one chunk gives one
    /// `PaneAttentionRaised`, with the reason `Notify` and the read time of
    /// the first `BEL`.
    pub(crate) fn apply_program_facts(
        &mut self,
        pane_id: PaneId,
        program_facts: Vec<TimedProgramFact>,
        reference_read_at: SystemTime,
        reference_read_instant: Instant,
    ) -> Vec<Event> {
        let mut emitted_events = Vec::new();
        let attention_before = self
            .find_pane_attention(pane_id)
            .map(|attention| (attention.get_shown_reason().clone(), attention.raised_at));
        let is_pane_watched = self.is_pane_watched(pane_id);
        let mut raised_reason_kinds = Vec::new();
        for timed_program_fact in program_facts {
            let read_instant = timed_program_fact.read_instant;
            let read_age = reference_read_instant.saturating_duration_since(read_instant);
            let read_at = reference_read_at
                .checked_sub(read_age)
                .unwrap_or(reference_read_at);
            match timed_program_fact.program_fact {
                ProgramFact::PromptInput => {
                    self.record_prompt_input_sequence(pane_id, read_instant);
                }
                ProgramFact::CommandStarted => {
                    self.clear_prompt_input_sequence(pane_id);
                    self.command_started_at_by_pane_id
                        .insert(pane_id, read_instant);
                    emitted_events.push(Event::PaneCommandStarted(PaneCommandStarted { pane_id }));
                }
                ProgramFact::CommandFinished { exit_code } => {
                    let elapsed_secs =
                        self.command_started_at_by_pane_id
                            .remove(&pane_id)
                            .map(|started_at| {
                                let elapsed_duration =
                                    read_instant.saturating_duration_since(started_at);
                                u32::try_from(elapsed_duration.as_secs()).unwrap_or(u32::MAX)
                            });
                    emitted_events
                        .push(Event::PaneCommandFinished(PaneCommandFinished { pane_id }));
                    let is_long_enough = elapsed_secs
                        .is_none_or(|elapsed_secs| elapsed_secs >= MIN_ATTENTION_COMMAND_SECONDS);
                    if is_long_enough && !is_pane_watched {
                        raised_reason_kinds.extend(self.raise_pane_attention(
                            pane_id,
                            AttentionReason::CommandFinished {
                                exit_code,
                                elapsed_secs,
                            },
                            None,
                            read_at,
                        ));
                    }
                }
                ProgramFact::Bell => {
                    if !is_pane_watched {
                        raised_reason_kinds.extend(self.raise_pane_attention(
                            pane_id,
                            AttentionReason::Bell,
                            None,
                            read_at,
                        ));
                    }
                }
                ProgramFact::Notify {
                    title,
                    body,
                    notification_id,
                    notification_sequence,
                } => {
                    self.relay_program_notification(
                        pane_id,
                        &title,
                        &body,
                        &notification_id,
                        notification_sequence,
                        read_instant,
                        read_at,
                    );
                    if !is_pane_watched {
                        raised_reason_kinds.extend(self.raise_pane_attention(
                            pane_id,
                            AttentionReason::Notify { title, body },
                            notification_id,
                            read_at,
                        ));
                    }
                }
                ProgramFact::NotificationWithdrawn { notification_id } => {
                    self.relay_notification_withdrawal(pane_id, &notification_id, read_instant);
                    self.withdraw_pane_notification(pane_id, &notification_id);
                }
                ProgramFact::ProgramStatus(program_status_fact) => {
                    raised_reason_kinds.extend(self.apply_pane_program_status_fact(
                        pane_id,
                        program_status_fact,
                        read_at,
                        is_pane_watched,
                    ));
                }
            }
        }
        emitted_events.extend(self.report_pane_attention_change(pane_id, attention_before));
        for raised_reason_kind in raised_reason_kinds {
            self.post_pane_attention_notification(pane_id, raised_reason_kind);
        }
        emitted_events
    }

    /// Apply `program_status_fact`, read at `read_at`, to `pane_id`'s program
    /// status records ([`apply_program_status_fact`]). A reported record takes
    /// `is_seen: is_pane_watched`. The reason the fact raises makes the pane
    /// wait ([`Self::raise_pane_attention`]) unless `is_pane_watched`, and
    /// its kind is returned. Then each program status reason whose record no
    /// longer holds the state that raised it is removed: a report into another
    /// state, a `clear`, a prompt start, a RIS, or the removal of the record
    /// written longest ago. A pane no session holds changes nothing and
    /// returns `None`.
    ///
    /// Example: pane 5 waits on `ProgramBlocked { record_id: "", .. }` and
    /// `Bell`, and its program reports `state=working`. The root record
    /// becomes `working`, and pane 5 waits on `Bell` alone.
    fn apply_pane_program_status_fact(
        &mut self,
        pane_id: PaneId,
        program_status_fact: ProgramStatusFact,
        read_at: SystemTime,
        is_pane_watched: bool,
    ) -> Option<AttentionReasonKind> {
        let pane_record = self
            .get_session_for_pane_mut(pane_id)
            .and_then(|session| session.panes.get_pane_record_mut_by_id(pane_id))?;
        let raised_reason = apply_program_status_fact(
            &mut pane_record.program_status_records,
            program_status_fact,
            read_at,
            is_pane_watched,
            pane_record.attention.as_ref(),
        );
        let raised_reason_kind = match raised_reason {
            Some(raised_reason) if !is_pane_watched => {
                self.raise_pane_attention(pane_id, raised_reason, None, read_at)
            }
            _ => None,
        };
        self.remove_settled_program_status_reasons(pane_id);
        raised_reason_kind
    }

    /// Remove each pending reason of `pane_id` that is a program status
    /// reason whose record id the pane holds in no record in the state that
    /// raised it. Every other reason stays. The wait ends when no reason is
    /// left. A pane that waits for nobody stays as it is.
    fn remove_settled_program_status_reasons(&mut self, pane_id: PaneId) {
        let Some(session) = self.get_session_for_pane_mut(pane_id) else {
            return;
        };
        let Some(pane_record) = session.panes.get_pane_record_by_id(pane_id) else {
            return;
        };
        let Some(attention) = pane_record.attention.clone() else {
            return;
        };
        let program_status_records = &pane_record.program_status_records;
        let is_settled = |pending_reason: &PendingAttentionReason| {
            let Some((raising_record_id, raising_program_status_state)) =
                pending_reason.reason.find_raising_program_status_record()
            else {
                return false;
            };
            !program_status_records.iter().any(|program_status_record| {
                program_status_record.record_id == raising_record_id
                    && program_status_record.program_status_state == raising_program_status_state
            })
        };
        if !attention.list_pending_reasons().iter().any(is_settled) {
            return;
        }
        let remaining_attention = attention.remove_pending_reasons(is_settled);
        session.set_pane_attention(pane_id, remaining_attention);
    }

    /// Post the pending reason of `attention_reason_kind` that `pane_id` waits
    /// on to its session's notification queue as one entry from the program
    /// in the pane, `source: Program { pane_label: <pane> }`, with the subject
    /// `Pane { pane_id, attention_reason_kind: Some(<kind>) }`
    /// ([`Self::post_session_program_notification`]), and add the kind to the
    /// pane's `notified_attention_kinds`.
    ///
    /// `<pane>` is the pane's name and folder, two blank cells between them
    /// ([`fit_pane_label`]), or `pane …a1b2` ([`PaneId::format_short_label`])
    /// for a pane with neither. The entry text reads `<place> · <what>`.
    /// `<place>` is the name of the tab that holds the pane, or `floating` for
    /// a floating pane. `<what>` and the severity come from
    /// [`AttentionReason::format_notification_entry`], and ` · <what>` drops
    /// out when `<what>` is empty.
    ///
    /// Nothing is posted for a bell, for a kind the pane's
    /// `notified_attention_kinds` already holds, for a kind with no pending
    /// reason, and for a pane that no tab and no floating pane holds.
    ///
    /// Example: `codex` in pane `…a1b2` on tab `agents` reports `blocked`
    /// with the kind `question` and the message `Which branch?`. The session
    /// posts the `Warning` entry `agents · codex: blocked (question) — Which
    /// branch?` from `Program { pane_label: "pane …a1b2" }`.
    fn post_pane_attention_notification(
        &mut self,
        pane_id: PaneId,
        attention_reason_kind: AttentionReasonKind,
    ) {
        let Some(session) = self.get_session_for_pane_mut(pane_id) else {
            return;
        };
        let Some(pane_record) = session.panes.get_pane_record_by_id(pane_id) else {
            return;
        };
        if pane_record
            .notified_attention_kinds
            .contains(&attention_reason_kind)
        {
            return;
        }
        let Some(pending_reason) = pane_record.attention.as_ref().and_then(|attention| {
            attention
                .list_pending_reasons()
                .iter()
                .find(|pending_reason| {
                    pending_reason.reason.get_reason_kind() == attention_reason_kind
                })
        }) else {
            return;
        };
        let Some((severity, reason_text)) = pending_reason
            .reason
            .format_notification_entry(&pane_record.program_status_records)
        else {
            return;
        };
        let place = if let Some(tab) = session.find_tab_by_pane_id(pane_id) {
            tab.get_tab_name().to_owned()
        } else if session
            .floating_set
            .find_floating_pane_by_pane_id(pane_id)
            .is_some()
        {
            "floating".to_owned()
        } else {
            return;
        };
        let session_id = session.session_id;
        session
            .panes
            .get_pane_record_mut_by_id(pane_id)
            .expect("the record read above")
            .notified_attention_kinds
            .push(attention_reason_kind);
        let resolved_label = self.resolve_pane_label(pane_id);
        let mut pane_label = fit_pane_label(
            resolved_label.pane_name.as_deref(),
            resolved_label.pane_folder.as_deref(),
            u16::MAX,
        )
        .into_text();
        if pane_label.is_empty() {
            pane_label = pane_id.format_short_label();
        }
        let notification_text = if reason_text.is_empty() {
            place
        } else {
            format!("{place} · {reason_text}")
        };
        self.post_session_program_notification(
            session_id,
            &pane_label,
            severity,
            &notification_text,
            Some(NotificationSubject::Pane {
                pane_id,
                attention_reason_kind: Some(attention_reason_kind),
            }),
        );
    }

    /// What `pane_id` waits for, or `None` for a pane that waits for nobody
    /// and a pane no session holds.
    fn find_pane_attention(&self, pane_id: PaneId) -> Option<&Attention> {
        self.get_session_for_pane(pane_id)?
            .panes
            .get_pane_record_by_id(pane_id)?
            .attention
            .as_ref()
    }

    /// Whether an attached client whose terminal reported
    /// [`TerminalFocus::Focused`] holds `pane_id` as its active focused pane.
    fn is_pane_watched(&self, pane_id: PaneId) -> bool {
        self.get_session_for_pane(pane_id).is_some_and(|session| {
            session.clients.list_attached_clients().any(|client| {
                client.get_terminal_focus() == TerminalFocus::Focused
                    && client.get_active_focused_pane_id() == Some(pane_id)
            })
        })
    }

    /// Make `pane_id` wait for a person with `reason`, read at `read_at`, and
    /// return `reason`'s kind. `withdrawable_notification_id` is the OSC 99
    /// id that removes the reason, or `None`.
    ///
    /// Nothing changes, and `None` is returned, when `koshi.kdl` switches off
    /// `reason`'s kind (`AttentionConfig::should_raise_for`) and when no
    /// session holds the pane. A pane that waits for nobody takes
    /// `raised_at: read_at`. A pane that already waits keeps its `raised_at`,
    /// and `reason` replaces the pending reason of its kind
    /// ([`Attention::add_pending_reason`]). The session writes the attention
    /// ([`Session::set_pane_attention`](koshi_session::session::state::Session::set_pane_attention)).
    fn raise_pane_attention(
        &mut self,
        pane_id: PaneId,
        reason: AttentionReason,
        withdrawable_notification_id: Option<String>,
        read_at: SystemTime,
    ) -> Option<AttentionReasonKind> {
        let attention_reason_kind = reason.get_reason_kind();
        if !self
            .config
            .attention
            .should_raise_for(attention_reason_kind)
        {
            return None;
        }
        let session = self.get_session_for_pane_mut(pane_id)?;
        let held_attention = session
            .panes
            .get_pane_record_by_id(pane_id)?
            .attention
            .clone();
        let pending_reason = PendingAttentionReason {
            reason,
            withdrawable_notification_id,
        };
        let attention = match held_attention {
            Some(mut held_attention) => {
                held_attention.add_pending_reason(pending_reason);
                held_attention
            }
            None => Attention::from_pending_reason(read_at, pending_reason),
        };
        session.set_pane_attention(pane_id, Some(attention));
        Some(attention_reason_kind)
    }

    /// Remove the pending reason of `pane_id` that the OSC 99 notification
    /// `notification_id` set, because its program withdrew it. Every other
    /// reason stays. The wait ends when no reason is left. A pane that waits
    /// for nobody stays as it is.
    fn withdraw_pane_notification(&mut self, pane_id: PaneId, notification_id: &str) {
        let Some(session) = self.get_session_for_pane_mut(pane_id) else {
            return;
        };
        let Some(attention) = session
            .panes
            .get_pane_record_by_id(pane_id)
            .and_then(|pane_record| pane_record.attention.clone())
        else {
            return;
        };
        let is_withdrawn = |pending_reason: &PendingAttentionReason| {
            pending_reason.withdrawable_notification_id.as_deref() == Some(notification_id)
        };
        if !attention.list_pending_reasons().iter().any(is_withdrawn) {
            return;
        }
        session.set_pane_attention(pane_id, attention.remove_pending_reasons(is_withdrawn));
    }

    /// The event that reports how `pane_id`'s attention changed since
    /// `attention_before`, the shown reason and `raised_at` it had before:
    /// [`Event::PaneAttentionRaised`] with the shown reason
    /// ([`Attention::get_shown_reason`]) when it shows another reason or has
    /// another `raised_at`, [`Event::PaneAttentionCleared`] with
    /// `client_id: None` when it waited and waits no more, and `None` when
    /// nothing changed or no session holds the pane.
    fn report_pane_attention_change(
        &self,
        pane_id: PaneId,
        attention_before: Option<(AttentionReason, SystemTime)>,
    ) -> Option<Event> {
        let session = self.get_session_for_pane(pane_id)?;
        let attention_after = session
            .panes
            .get_pane_record_by_id(pane_id)?
            .attention
            .as_ref();
        let tab_id = session
            .find_tab_by_pane_id(pane_id)
            .map(|tab| tab.get_tab_id());
        let Some(attention_after) = attention_after else {
            attention_before.as_ref()?;
            return Some(Event::PaneAttentionCleared(PaneAttentionCleared {
                pane_id,
                tab_id,
                client_id: None,
            }));
        };
        let shown_reason_after = attention_after.get_shown_reason();
        let is_unchanged = attention_before.is_some_and(|(reason_before, raised_at_before)| {
            &reason_before == shown_reason_after && raised_at_before == attention_after.raised_at
        });
        if is_unchanged {
            return None;
        }
        Some(Event::PaneAttentionRaised(PaneAttentionRaised {
            pane_id,
            tab_id,
            reason: shown_reason_after.clone(),
            raised_at: attention_after.raised_at,
        }))
    }

    /// Record that `client_id` attended `pane_id`: every program status record
    /// of the pane reads `is_seen: true` and stays, the pane's
    /// `notified_attention_kinds` empties, and the pane's wait ends with one
    /// published [`Event::PaneAttentionCleared`] naming `client_id`. A pane
    /// that waits for nobody publishes nothing, and a pane no session holds
    /// changes nothing.
    pub(crate) fn clear_attended_pane_attention(&mut self, client_id: ClientId, pane_id: PaneId) {
        let Some(session) = self.get_session_for_pane_mut(pane_id) else {
            return;
        };
        if let Some(pane_record) = session.panes.get_pane_record_mut_by_id(pane_id) {
            for program_status_record in &mut pane_record.program_status_records {
                program_status_record.is_seen = true;
            }
            pane_record.notified_attention_kinds.clear();
        }
        if session.set_pane_attention(pane_id, None).is_none() {
            return;
        }
        let tab_id = session
            .find_tab_by_pane_id(pane_id)
            .map(|tab| tab.get_tab_id());
        let cleared_event = Event::PaneAttentionCleared(PaneAttentionCleared {
            pane_id,
            tab_id,
            client_id: Some(client_id),
        });
        self.publish_events(&[cleared_event]);
    }

    /// The pane that takes `client_id`'s input
    /// ([`Client::get_active_focused_pane_id`](koshi_session::client::Client::get_active_focused_pane_id)),
    /// or `None` for a client no session holds and a client with no such pane.
    pub(crate) fn find_active_focused_pane_id(&self, client_id: ClientId) -> Option<PaneId> {
        self.get_session_for_client(client_id)?
            .clients
            .get_client_by_id(client_id)?
            .get_active_focused_pane_id()
    }

    /// End the wait of the pane that takes `client_id`'s input after a command
    /// of `client_id`'s own key binding or mouse, when that pane is not
    /// `focused_pane_id_before`, the pane that took the input before the
    /// command ([`clear_attended_pane_attention`](Self::clear_attended_pane_attention)).
    /// When the command removed `focused_pane_id_before` from every session,
    /// nothing ends.
    ///
    /// Example: Alice reads tab 2 while pane 3 in tab 1 waits. Her
    /// `core:focus-tab` to tab 1 lands her input on pane 3, and pane 3 stops
    /// waiting. The same switch from a script's `koshi focus-tab` is not a
    /// key binding of Alice's, and the caller does not call this. Her
    /// `core:close-pane` on the last pane of tab 2 also moves her input to
    /// pane 3, and pane 3 keeps waiting.
    pub(crate) fn clear_attention_on_focus_landing(
        &mut self,
        client_id: ClientId,
        focused_pane_id_before: Option<PaneId>,
    ) {
        let Some(focused_pane_id) = self.find_active_focused_pane_id(client_id) else {
            return;
        };
        if Some(focused_pane_id) == focused_pane_id_before {
            return;
        }
        let is_pane_before_removed = focused_pane_id_before
            .is_some_and(|pane_id_before| self.get_session_for_pane(pane_id_before).is_none());
        if is_pane_before_removed {
            return;
        }
        self.clear_attended_pane_attention(client_id, focused_pane_id);
    }

    /// Record the keyboard focus `client_id`'s terminal reported:
    /// [`TerminalFocus::Focused`] for `is_terminal_focused` `true` (`CSI I`),
    /// [`TerminalFocus::Unfocused`] for `false` (`CSI O`). The first report
    /// after [`TerminalFocus::Unreported`] marks the client's frame changed
    /// ([`mark_client_view_changed`](Self::mark_client_view_changed)): the
    /// frame shows the wait of the pane that takes the client's input from
    /// then on. A `CSI I` also ends the wait of the pane that takes the
    /// client's input, naming the client
    /// ([`clear_attended_pane_attention`](Self::clear_attended_pane_attention)).
    /// A client no session holds changes nothing.
    pub(crate) fn handle_terminal_focus_change(
        &mut self,
        client_id: ClientId,
        is_terminal_focused: bool,
    ) {
        let terminal_focus = if is_terminal_focused {
            TerminalFocus::Focused
        } else {
            TerminalFocus::Unfocused
        };
        let Some(client) = self.get_client_mut(client_id) else {
            return;
        };
        let is_first_focus_report = client.get_terminal_focus() == TerminalFocus::Unreported;
        client.set_terminal_focus(terminal_focus);
        let focused_pane_id = client.get_active_focused_pane_id();
        if is_first_focus_report {
            self.mark_client_view_changed(client_id);
        }
        if !is_terminal_focused {
            return;
        }
        let Some(focused_pane_id) = focused_pane_id else {
            return;
        };
        self.clear_attended_pane_attention(client_id, focused_pane_id);
    }
}

#[cfg(test)]
mod tests;
