//! Input sequence numbers a session sends to each viewing subscriber.
//!
//! A subscriber that sent numbered input learns which of its inputs the pane
//! took, which of those inputs the pane held for at least 50 milliseconds
//! before the frame was built, and the input that was newest when the shell
//! last entered its prompt (`OSC 133 B`). The frame carries the first two
//! values while an input it names is unsettled. The frame carries the prompt
//! value once in the first frame the writing thread takes after each `B`. A
//! command that the shell starts (`OSC 133 C`) before that frame drops the value.
//!
//! Example: a subscriber sends keys numbered 7 and 8. The pane took both. The
//! next frame says `taken_input_sequence = 8`; 50 milliseconds later, one more
//! frame says `settled_input_sequence = 8`. After the shell writes
//! `ESC ] 133 ; B BEL`, the next frame taken by the writing thread says
//! `prompt_input_sequence = 8` when no newer input reached the pane.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use koshi_core::ids::{ClientId, PaneId};
use koshi_renderer::snapshot::{PaneInputSequences, RenderSnapshot};

/// Time a pane must hold an input before a frame's settled number names it.
pub(crate) const INPUT_SEQUENCE_SETTLE_DURATION: Duration = Duration::from_millis(50);

/// Time after an input's take during which a held prompt fact can still name it.
pub(crate) const INPUT_SEQUENCE_PROMPT_HISTORY_DURATION: Duration =
    koshi_terminal::engine::SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION;

/// Numbers a subscriber sent that the pane took, with their take times, and
/// frames queued but not yet taken by the subscriber's writing thread.
#[derive(Debug, Default)]
pub(crate) struct InputSequenceView {
    has_numbered_input: bool,
    pane_by_id: HashMap<PaneId, PaneInputSequenceState>,
    queued_frames: VecDeque<QueuedInputSequenceFrame>,
}

#[derive(Debug, Default)]
struct PaneInputSequenceState {
    unsettled_inputs: VecDeque<UnsettledInputTake>,
    settled_inputs: VecDeque<SettledInputTake>,
    reported_settled_input_sequence: Option<NonZeroU64>,
    pending_prompt: Option<PendingPromptInputSequence>,
}

#[derive(Debug)]
struct UnsettledInputTake {
    input_sequence: NonZeroU64,
    taken_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct SettledInputTake {
    input_sequence: NonZeroU64,
    taken_at: Instant,
}

#[derive(Debug)]
struct PendingPromptInputSequence {
    input_sequence: NonZeroU64,
    queued_frame_number: Option<u64>,
}

#[derive(Debug)]
struct QueuedInputSequenceFrame {
    frame_number: u64,
    pane_values: Vec<(PaneId, PaneInputSequenceValue)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaneInputSequenceValue {
    taken_input_sequence: Option<NonZeroU64>,
    settled_input_sequence: Option<NonZeroU64>,
    prompt_input_sequence: Option<NonZeroU64>,
}

impl InputSequenceView {
    /// Record that the pane took `input_sequence` at `taken_at`. Numbers are
    /// assigned in the client's send order and strictly increase, so a number
    /// not above the newest one recorded for the pane is ignored.
    pub(crate) fn record_input_taken(
        &mut self,
        pane_id: PaneId,
        input_sequence: NonZeroU64,
        taken_at: Instant,
    ) {
        self.has_numbered_input = true;
        let pane_sequence_state = self.pane_by_id.entry(pane_id).or_default();
        let newest_recorded = pane_sequence_state
            .unsettled_inputs
            .back()
            .map(|unsettled_input| unsettled_input.input_sequence)
            .or_else(|| {
                pane_sequence_state
                    .settled_inputs
                    .back()
                    .map(|settled_input| settled_input.input_sequence)
            });
        if newest_recorded.is_some_and(|newest_recorded| input_sequence <= newest_recorded) {
            return;
        }
        pane_sequence_state
            .unsettled_inputs
            .push_back(UnsettledInputTake {
                input_sequence,
                taken_at,
            });
    }

    /// Record that the shell entered its prompt after output read at
    /// `prompt_read_at`. The prompt sequence is the newest input of this
    /// subscriber that the pane took no later than `prompt_read_at`.
    pub(crate) fn record_prompt_input(&mut self, pane_id: PaneId, prompt_read_at: Instant) -> bool {
        if !self.has_numbered_input {
            return false;
        }
        let Some(pane_sequence_state) = self.pane_by_id.get_mut(&pane_id) else {
            return false;
        };
        let settled_candidate = pane_sequence_state
            .settled_inputs
            .iter()
            .rev()
            .find(|settled_input| settled_input.taken_at <= prompt_read_at)
            .map(|settled_input| settled_input.input_sequence);
        let unsettled_candidate = pane_sequence_state
            .unsettled_inputs
            .iter()
            .rev()
            .find(|unsettled_input| unsettled_input.taken_at <= prompt_read_at)
            .map(|unsettled_input| unsettled_input.input_sequence);
        let Some(prompt_input_sequence) = unsettled_candidate.or(settled_candidate) else {
            return false;
        };
        pane_sequence_state.pending_prompt = Some(PendingPromptInputSequence {
            input_sequence: prompt_input_sequence,
            queued_frame_number: None,
        });
        true
    }

    /// Drop the prompt value of `pane_id` that no taken frame carried.
    pub(crate) fn clear_prompt_input(&mut self, pane_id: PaneId) {
        if let Some(pane_sequence_state) = self.pane_by_id.get_mut(&pane_id) {
            pane_sequence_state.pending_prompt = None;
        }
    }

    /// Remove input state for a pane that no longer exists.
    pub(crate) fn remove_absent_panes(&mut self, is_pane_present: impl Fn(PaneId) -> bool) {
        self.pane_by_id
            .retain(|pane_id, _| is_pane_present(*pane_id));
        self.queued_frames.retain_mut(|queued_frame| {
            queued_frame
                .pane_values
                .retain(|(pane_id, _)| is_pane_present(*pane_id));
            !queued_frame.pane_values.is_empty()
        });
    }

    /// Move every input the pane held for at least
    /// [`INPUT_SEQUENCE_SETTLE_DURATION`] into the settled value. Returns
    /// whether a subscriber's view changed and needs a new frame.
    pub(crate) fn advance_to(&mut self, current_time: Instant) -> bool {
        if !self.has_numbered_input {
            return false;
        }
        let mut has_changed = false;
        for pane_sequence_state in self.pane_by_id.values_mut() {
            let settled_before = pane_sequence_state
                .settled_inputs
                .back()
                .map(|settled_input| settled_input.input_sequence);
            while pane_sequence_state
                .unsettled_inputs
                .front()
                .is_some_and(|unsettled_input| {
                    unsettled_input.taken_at + INPUT_SEQUENCE_SETTLE_DURATION <= current_time
                })
            {
                let unsettled_input = pane_sequence_state
                    .unsettled_inputs
                    .pop_front()
                    .expect("front input exists");
                pane_sequence_state
                    .settled_inputs
                    .push_back(SettledInputTake {
                        input_sequence: unsettled_input.input_sequence,
                        taken_at: unsettled_input.taken_at,
                    });
            }
            let settled_changed = pane_sequence_state
                .settled_inputs
                .back()
                .map(|settled_input| settled_input.input_sequence)
                != settled_before;
            if settled_changed
                && pane_sequence_state
                    .settled_inputs
                    .back()
                    .is_some_and(|settled_input| {
                        pane_sequence_state.reported_settled_input_sequence
                            != Some(settled_input.input_sequence)
                    })
            {
                has_changed = true;
            }
            prune_settled_input_history(pane_sequence_state, current_time);
        }
        has_changed
    }

    /// The earliest time at which an unsettled input becomes settled. `None`
    /// when no input unsettles.
    pub(crate) fn find_next_settlement_deadline(&self) -> Option<Instant> {
        self.pane_by_id
            .values()
            .filter_map(|state| {
                state.unsettled_inputs.front().map(|unsettled_input| {
                    unsettled_input.taken_at + INPUT_SEQUENCE_SETTLE_DURATION
                })
            })
            .min()
    }

    /// Write this subscriber's numbers into every shown pane snapshot and
    /// return the per-pane values the built frame carries. A frame with no
    /// value carries no pane input sequence object.
    pub(crate) fn apply_to_snapshot(
        &self,
        snapshot: &mut RenderSnapshot,
    ) -> Vec<(PaneId, PaneInputSequenceValue)> {
        let mut frame_values = Vec::new();
        for pane_snapshot in &mut snapshot.pane_snapshots {
            let Some(pane_sequence_state) = self.pane_by_id.get(&pane_snapshot.pane_id) else {
                pane_snapshot.input_sequences = None;
                continue;
            };
            let newest_unsettled = pane_sequence_state
                .unsettled_inputs
                .back()
                .map(|unsettled_input| unsettled_input.input_sequence);
            let taken_input_sequence = newest_unsettled;
            let settled_input_sequence = if !pane_sequence_state.unsettled_inputs.is_empty() {
                pane_sequence_state
                    .settled_inputs
                    .back()
                    .map(|settled_input| settled_input.input_sequence)
            } else if let Some(settled_input) = pane_sequence_state.settled_inputs.back() {
                (pane_sequence_state.reported_settled_input_sequence
                    != Some(settled_input.input_sequence))
                .then_some(settled_input.input_sequence)
            } else {
                None
            };
            let prompt_input_sequence =
                self.prompt_input_sequence_for_next_frame(pane_sequence_state);
            if taken_input_sequence.is_none()
                && settled_input_sequence.is_none()
                && prompt_input_sequence.is_none()
            {
                pane_snapshot.input_sequences = None;
                continue;
            }
            pane_snapshot.input_sequences = Some(PaneInputSequences {
                taken_input_sequence,
                settled_input_sequence,
                prompt_input_sequence,
            });
            frame_values.push((
                pane_snapshot.pane_id,
                PaneInputSequenceValue {
                    taken_input_sequence,
                    settled_input_sequence,
                    prompt_input_sequence,
                },
            ));
        }
        frame_values
    }

    fn prompt_input_sequence_for_next_frame(
        &self,
        pane_sequence_state: &PaneInputSequenceState,
    ) -> Option<NonZeroU64> {
        pane_sequence_state
            .pending_prompt
            .as_ref()
            .filter(|pending_prompt| {
                pending_prompt.queued_frame_number.is_none()
                    || self.queued_frames.back().is_some_and(|queued_frame| {
                        pending_prompt.queued_frame_number == Some(queued_frame.frame_number)
                    })
            })
            .map(|pending_prompt| pending_prompt.input_sequence)
    }

    /// Record that a frame built from `pane_values` was queued as
    /// `frame_number`. A prompt value in this frame waits for the writing
    /// thread to take this frame or a later one.
    pub(crate) fn record_frame_queued(
        &mut self,
        frame_number: u64,
        pane_values: Vec<(PaneId, PaneInputSequenceValue)>,
    ) {
        let mut needs_take_acknowledgment = false;
        for (pane_id, pane_sequence_value) in &pane_values {
            let Some(pane_sequence_state) = self.pane_by_id.get_mut(pane_id) else {
                continue;
            };
            if let (Some(prompt_input_sequence), Some(pending_prompt)) = (
                pane_sequence_value.prompt_input_sequence,
                pane_sequence_state.pending_prompt.as_mut(),
            ) {
                if pending_prompt.input_sequence == prompt_input_sequence
                    && pending_prompt.queued_frame_number.is_none()
                {
                    pending_prompt.queued_frame_number = Some(frame_number);
                }
            }
            if pane_sequence_value.settled_input_sequence.is_some()
                || pane_sequence_value.prompt_input_sequence.is_some()
            {
                needs_take_acknowledgment = true;
            }
        }
        if !needs_take_acknowledgment {
            return;
        }
        let queued_frame = QueuedInputSequenceFrame {
            frame_number,
            pane_values,
        };
        if let Some(tail) = self.queued_frames.back_mut() {
            if tail.frame_number == frame_number {
                *tail = queued_frame;
                return;
            }
        }
        self.queued_frames.push_back(queued_frame);
    }

    /// The lowest queued frame number whose values wait for the writing thread
    /// to take it.
    pub(crate) fn find_first_queued_frame_number(&self) -> Option<u64> {
        self.queued_frames.front().map(|frame| frame.frame_number)
    }

    /// Count all queued values from frames `frame_number <= taken_frame_count`
    /// as taken. A settled value becomes reported. A prompt value clears the
    /// pending prompt it names.
    pub(crate) fn record_frames_taken(&mut self, taken_frame_count: u64) {
        while let Some(queued_frame) = self.queued_frames.front() {
            if queued_frame.frame_number > taken_frame_count {
                break;
            }
            let queued_frame = self.queued_frames.pop_front().expect("front frame exists");
            for (pane_id, pane_sequence_value) in queued_frame.pane_values {
                let Some(pane_sequence_state) = self.pane_by_id.get_mut(&pane_id) else {
                    continue;
                };
                if let Some(settled_input_sequence) = pane_sequence_value.settled_input_sequence {
                    let is_newer_reported = pane_sequence_state
                        .reported_settled_input_sequence
                        .is_none_or(|reported| settled_input_sequence > reported);
                    if is_newer_reported {
                        pane_sequence_state.reported_settled_input_sequence =
                            Some(settled_input_sequence);
                    }
                }
                if let Some(prompt_input_sequence) = pane_sequence_value.prompt_input_sequence {
                    let is_same_pending_prompt = pane_sequence_state
                        .pending_prompt
                        .as_ref()
                        .is_some_and(|pending_prompt| {
                            pending_prompt.input_sequence == prompt_input_sequence
                                && pending_prompt.queued_frame_number
                                    == Some(queued_frame.frame_number)
                        });
                    if is_same_pending_prompt {
                        pane_sequence_state.pending_prompt = None;
                    }
                }
            }
        }
    }
}

fn prune_settled_input_history(
    pane_sequence_state: &mut PaneInputSequenceState,
    current_time: Instant,
) {
    let Some(history_cutoff) = current_time.checked_sub(INPUT_SEQUENCE_PROMPT_HISTORY_DURATION)
    else {
        return;
    };
    let latest_before_cutoff = pane_sequence_state
        .settled_inputs
        .iter()
        .rfind(|settled_input| settled_input.taken_at < history_cutoff)
        .copied();
    pane_sequence_state
        .settled_inputs
        .retain(|settled_input| settled_input.taken_at >= history_cutoff);
    if let Some(settled_input) = latest_before_cutoff {
        pane_sequence_state.settled_inputs.push_front(settled_input);
    }
}

impl crate::server::Server {
    /// Write `input_bytes` to `pane_id`, and return the instant the pane took
    /// them, or `None` when the pane refuses them. Everything the program prints
    /// in answer is read at or after that instant.
    pub(crate) fn write_timed_pane_input(
        &self,
        pane_id: PaneId,
        input_bytes: &[u8],
    ) -> Option<Instant> {
        let taken_at = Instant::now();
        self.get_pty_backend()
            .write_pane_input(pane_id, input_bytes)
            .ok()?;
        Some(taken_at)
    }

    /// Record numbered inputs `client_id`'s pane took, in send order, at
    /// `taken_at`, for the subscriber that views `client_id`.
    pub(crate) fn record_numbered_inputs_taken(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        input_sequences: impl IntoIterator<Item = NonZeroU64>,
        taken_at: Instant,
    ) {
        let Some(client_session_id) = self
            .get_session_for_client(client_id)
            .map(|session| session.session_id)
        else {
            return;
        };
        let input_sequences: Vec<_> = input_sequences.into_iter().collect();
        for subscription_index in 0..self.subscriptions.len() {
            let viewing_client_id = self.subscriptions[subscription_index].client_id;
            if viewing_client_id != client_id
                || self
                    .get_session_for_client(viewing_client_id)
                    .is_none_or(|session| session.session_id != client_session_id)
            {
                continue;
            }
            let frame_subscription = &mut self.subscriptions[subscription_index];
            let mut has_recorded = false;
            for input_sequence in &input_sequences {
                frame_subscription.input_sequence_view.record_input_taken(
                    pane_id,
                    *input_sequence,
                    taken_at,
                );
                has_recorded = true;
            }
            if has_recorded {
                frame_subscription.frame_pace.mark_view_changed();
            }
        }
    }

    /// Record that pane `pane_id`'s shell entered its input prompt after output
    /// read at `prompt_read_at`.
    pub(crate) fn record_prompt_input_sequence(
        &mut self,
        pane_id: PaneId,
        prompt_read_at: Instant,
    ) {
        for frame_subscription in &mut self.subscriptions {
            if frame_subscription
                .input_sequence_view
                .record_prompt_input(pane_id, prompt_read_at)
            {
                frame_subscription.frame_pace.mark_view_changed();
            }
        }
    }

    /// Record that pane `pane_id`'s shell left its input prompt to run a command.
    pub(crate) fn clear_prompt_input_sequence(&mut self, pane_id: PaneId) {
        for frame_subscription in &mut self.subscriptions {
            frame_subscription
                .input_sequence_view
                .clear_prompt_input(pane_id);
        }
    }

    /// Advance every subscriber's input sequences to `current_time`, remove
    /// panes no longer present, mark frames whose settled or prompt values
    /// changed and frames due to name a last taken input, and count frames
    /// taken by writing threads.
    pub(crate) fn update_input_sequences(&mut self, current_time: Instant) {
        for subscription_index in 0..self.subscriptions.len() {
            let viewing_client_id = self.subscriptions[subscription_index].client_id;
            let mut input_sequence_view =
                std::mem::take(&mut self.subscriptions[subscription_index].input_sequence_view);
            match self.get_session_for_client(viewing_client_id) {
                Some(session) => input_sequence_view.remove_absent_panes(|pane_id| {
                    session.panes.get_pane_record_by_id(pane_id).is_some()
                }),
                None => input_sequence_view.remove_absent_panes(|_| false),
            }
            let has_changed = input_sequence_view.advance_to(current_time);
            self.subscriptions[subscription_index].input_sequence_view = input_sequence_view;
            let frame_subscription = &mut self.subscriptions[subscription_index];
            let is_input_report_due = frame_subscription
                .input_report_due_at
                .is_some_and(|input_report_due_at| input_report_due_at <= current_time);
            if is_input_report_due {
                frame_subscription.input_report_due_at = None;
            }
            if has_changed || is_input_report_due {
                frame_subscription.frame_pace.mark_view_changed();
            }
            self.record_all_frame_values_taken(subscription_index, current_time);
        }
    }

    /// Count both peer-input marks and input sequence values from the frames
    /// the subscriber's writing thread took. The lowest frame number either
    /// side waits for requests one notice.
    pub(crate) fn record_all_frame_values_taken(
        &mut self,
        subscription_index: usize,
        current_time: Instant,
    ) {
        let frame_subscription = &mut self.subscriptions[subscription_index];
        loop {
            let first_peer_frame_number = frame_subscription
                .peer_input_view
                .find_first_queued_frame_number();
            let first_sequence_frame_number = frame_subscription
                .input_sequence_view
                .find_first_queued_frame_number();
            let first_queued_frame_number =
                match (first_peer_frame_number, first_sequence_frame_number) {
                    (Some(peer), Some(sequence)) => Some(peer.min(sequence)),
                    (Some(peer), None) => Some(peer),
                    (None, Some(sequence)) => Some(sequence),
                    (None, None) => None,
                };
            let Some(first_queued_frame_number) = first_queued_frame_number else {
                return;
            };
            let Some(taken_frame_count) = self.event_bus.request_frame_taken_notice(
                frame_subscription.subscriber_id,
                first_queued_frame_number,
            ) else {
                return;
            };
            frame_subscription
                .peer_input_view
                .record_frames_taken(taken_frame_count, current_time);
            frame_subscription
                .input_sequence_view
                .record_frames_taken(taken_frame_count);
        }
    }
}

#[cfg(test)]
mod tests;
