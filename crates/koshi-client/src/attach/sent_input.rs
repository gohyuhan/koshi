//! The input an attachment sent and the session did not take yet.
//!
//! The viewer keeps each typed input it sends until a frame, or the answer to
//! an attach, says that the session took it. A connection that comes back gets
//! the inputs the session did not take, in order, before any newer one.
//!
//! While no link stands, typed input joins the same list
//! ([`Uplink::hold_offline_input`]). At the next link the viewer reads the age of
//! the oldest input in the list. At [`MAX_INPUT_AGE_DURATION`] or less it sends
//! the whole list, and above it nothing.
//!
//! Each input names the time the person typed it, on the uptime clock of the
//! session's machine ([`SessionClock`]). On a link that never ended, the session
//! refuses an input older than [`MAX_INPUT_AGE_DURATION`], and every input after
//! it, and the viewer drops them all ([`Uplink::take_input_report`]).
//!
//! After a drop, the viewer says how many keys were lost ([`LostInput`]), and
//! asks before the next Enter
//! ([`send_enter_question`](super::send_enter_question)).

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use koshi_core::command::Command;
use koshi_core::ids::CommandId;
use koshi_core::key::{KeyEventKind, KeyInput};
use koshi_core::notification::NotificationSeverity;
use koshi_core::resolve::DispatchPlan;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::protocol::{ClientRequest, IpcRequestKind, MAX_INPUT_AGE_DURATION};

use super::local_echo::remove_input_numbers;
use super::send_enter_question::is_pane_input;
use super::{hold_input_in, roll_back_held_lock_commands, HeldInput, InputHold, Uplink};
use crate::Client;

#[cfg(test)]
mod tests;

/// The longest round trip whose answer sets the session clock.
const MAX_CLOCK_ROUND_TRIP_DURATION: Duration = Duration::from_secs(1);

/// The uptime clock of the session's machine, as this viewer reads it: one
/// reading of that clock, and the uptime of this machine when the reading
/// arrived.
///
/// The reading is as old as its way to the viewer. An input therefore never
/// looks younger to the session than it is.
#[derive(Debug, Default)]
pub(super) struct SessionClock {
    /// The uptime of the session's machine, and the uptime of this machine when
    /// it arrived. `None` before the first reading.
    clock_reading: Option<(MachineUptime, MachineUptime)>,
    /// The `request_id` of the round trip request that waits for its answer, and
    /// the uptime of this machine when it was sent.
    waiting_round_trip_request: Option<(u64, MachineUptime)>,
}

impl SessionClock {
    /// Take `session_uptime` from an attach answer that arrived at
    /// `viewer_uptime`. A clock that holds a reading keeps it.
    pub(super) fn take_attach_answer(
        &mut self,
        session_uptime: Option<MachineUptime>,
        viewer_uptime: Option<MachineUptime>,
    ) {
        self.waiting_round_trip_request = None;
        if self.clock_reading.is_none() {
            self.clock_reading = session_uptime.zip(viewer_uptime);
        }
    }

    /// Note that the round trip request `request_id` went up at
    /// `viewer_uptime`.
    pub(super) fn note_round_trip_request(
        &mut self,
        request_id: u64,
        viewer_uptime: Option<MachineUptime>,
    ) {
        self.waiting_round_trip_request =
            viewer_uptime.map(|viewer_uptime| (request_id, viewer_uptime));
    }

    /// Take `session_uptime` from the answer to the round trip request
    /// `request_id`, which arrived at `viewer_uptime`. A round trip over
    /// [`MAX_CLOCK_ROUND_TRIP_DURATION`], the time this machine slept
    /// included, changes nothing while the clock holds a reading, and neither
    /// does an answer to another request.
    pub(super) fn take_round_trip_answer(
        &mut self,
        request_id: u64,
        session_uptime: Option<MachineUptime>,
        viewer_uptime: Option<MachineUptime>,
    ) {
        let Some((_, sent_at)) = self
            .waiting_round_trip_request
            .take_if(|(waiting_request_id, _)| *waiting_request_id == request_id)
        else {
            return;
        };
        let (Some(session_uptime), Some(viewer_uptime)) = (session_uptime, viewer_uptime) else {
            return;
        };
        let round_trip_ms = viewer_uptime
            .get_millis()
            .saturating_sub(sent_at.get_millis());
        if self.clock_reading.is_none()
            || Duration::from_millis(round_trip_ms) <= MAX_CLOCK_ROUND_TRIP_DURATION
        {
            self.clock_reading = Some((session_uptime, viewer_uptime));
        }
    }

    /// The uptime of the session's machine when this machine's uptime was
    /// `viewer_uptime`, or `None` with no reading. Example: the reading
    /// `9000` arrived at `5000`; `7000` gives `11000`, and `4000` gives
    /// `8000`.
    pub(super) fn find_session_uptime(
        &self,
        viewer_uptime: Option<MachineUptime>,
    ) -> Option<MachineUptime> {
        let (session_reading, viewer_reading) = self.clock_reading?;
        let session_uptime_ms = session_reading
            .get_millis()
            .saturating_add(viewer_uptime?.get_millis())
            .saturating_sub(viewer_reading.get_millis());
        Some(MachineUptime::from_millis(session_uptime_ms))
    }
}

/// One typed input the viewer sent and the session did not take yet.
#[derive(Debug)]
pub(super) struct UntakenInput {
    /// The request as it went up.
    pub(super) client_request: Arc<ClientRequest>,
    /// When the person typed the input, on this machine's uptime clock.
    pub(super) typed_at: Option<MachineUptime>,
}

/// Remove from `untaken_inputs` each input whose `request_id` is
/// `last_taken_request_id` or lower.
pub(super) fn remove_taken_inputs(
    untaken_inputs: &mut VecDeque<UntakenInput>,
    last_taken_request_id: u64,
) {
    while untaken_inputs.front().is_some_and(|untaken_input| {
        untaken_input.client_request.request_id <= last_taken_request_id
    }) {
        untaken_inputs.pop_front();
    }
}

/// How many keys, commands and pastes `request_kind` carries, as the limit on
/// held input counts them: each key of a `Keyboard`, none for a mouse round,
/// and one for every other request.
pub(super) fn count_request_inputs(request_kind: &IpcRequestKind) -> usize {
    match request_kind {
        IpcRequestKind::Keyboard { key_inputs, .. } => key_inputs.len(),
        IpcRequestKind::Mouse(_) | IpcRequestKind::NumberedMouse { .. } => 0,
        _ => 1,
    }
}

/// The key presses and key repeats in `key_inputs`.
fn count_key_presses(key_inputs: &[KeyInput]) -> usize {
    key_inputs
        .iter()
        .filter(|key_input| key_input.key_event_kind != KeyEventKind::Release)
        .count()
}

/// The typed input that did not reach the session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct LostInput {
    /// The key presses, key repeats and key-fired bindings.
    pub(super) key_count: usize,
    /// The pastes.
    pub(super) paste_count: usize,
    /// Whether a pane misses bytes: a key, a paste, or a binding that writes to
    /// a pane.
    pub(super) has_pane_input: bool,
}

impl LostInput {
    /// Count the input that `request_kind` carries. A key release, and a mouse
    /// round, count as nothing.
    pub(super) fn add_request(&mut self, request_kind: &IpcRequestKind) {
        match request_kind {
            IpcRequestKind::Keyboard { key_inputs, .. } => {
                self.key_count += count_key_presses(key_inputs);
            }
            IpcRequestKind::Paste { .. } => self.paste_count += 1,
            IpcRequestKind::SubmitCommand {
                fired_action: Some(_),
                ..
            } => self.key_count += 1,
            _ => return,
        }
        self.has_pane_input |= match request_kind {
            IpcRequestKind::SubmitCommand {
                command_envelope, ..
            } => is_pane_input(&command_envelope.command),
            _ => true,
        };
    }

    /// Count `held_input`, which never went up.
    pub(super) fn add_held_input(&mut self, held_input: &HeldInput) {
        match held_input {
            HeldInput::Keyboard { key_inputs, .. } => {
                self.key_count += count_key_presses(key_inputs);
                self.has_pane_input = true;
            }
            HeldInput::Paste { .. } => {
                self.paste_count += 1;
                self.has_pane_input = true;
            }
            HeldInput::LockCommand { .. } => self.key_count += 1,
            HeldInput::FiredBinding { dispatch_plan, .. } => {
                self.key_count += 1;
                self.has_pane_input |= matches!(
                    dispatch_plan,
                    DispatchPlan::Command(command) if is_pane_input(command)
                );
            }
        }
    }

    /// What was lost, such as `1 key`, `12 keys` or `12 keys and 1 paste`, or
    /// `None` when no key and no paste was lost.
    pub(super) fn format_counts(&self) -> Option<String> {
        let key_text = match self.key_count {
            0 => None,
            1 => Some("1 key".to_string()),
            key_count => Some(format!("{key_count} keys")),
        };
        let paste_text = match self.paste_count {
            0 => None,
            1 => Some("1 paste".to_string()),
            paste_count => Some(format!("{paste_count} pastes")),
        };
        match (key_text, paste_text) {
            (Some(key_text), Some(paste_text)) => Some(format!("{key_text} and {paste_text}")),
            (key_text, paste_text) => key_text.or(paste_text),
        }
    }
}

/// Whether `typed_at` is at most [`MAX_INPUT_AGE_DURATION`] before
/// `current_uptime`, both on this machine's uptime clock. A time that is not
/// known is too old.
pub(super) fn is_input_recent(
    typed_at: Option<MachineUptime>,
    current_uptime: Option<MachineUptime>,
) -> bool {
    let (Some(typed_at), Some(current_uptime)) = (typed_at, current_uptime) else {
        return false;
    };
    let input_age_ms = current_uptime
        .get_millis()
        .saturating_sub(typed_at.get_millis());
    Duration::from_millis(input_age_ms) <= MAX_INPUT_AGE_DURATION
}

impl Uplink {
    /// Start the list for the time with no link. The keys, fired bindings and
    /// pastes that the session did not take count toward its limit.
    pub(super) fn start_offline_hold(&mut self) {
        let untaken_input_count = self
            .untaken_inputs
            .iter()
            .map(|untaken_input| count_request_inputs(&untaken_input.client_request.request_kind))
            .sum();
        self.offline_hold = Some(InputHold::with_input_count(untaken_input_count));
    }

    /// Hold `held_input`, typed with no link, for the next link. While pane
    /// placement mode, the move chooser, floating pane move mode or another
    /// local input mode is on for `client`, the input goes to no pane and is
    /// dropped. The first input past the limit of [`InputHold`] drops the whole
    /// list, and so does each input after it. A dropped
    /// [`HeldInput::LockCommand`] puts back the lock mode it changed.
    pub(super) fn hold_offline_input(&mut self, client: &mut Client, held_input: HeldInput) {
        if client.find_viewer_local_input_mode().is_some() {
            roll_back_held_lock_commands(client, std::slice::from_ref(&held_input));
            return;
        }
        let dropped_inputs = hold_input_in(&mut self.offline_hold, held_input);
        for dropped_input in &dropped_inputs {
            self.lost_input.add_held_input(dropped_input);
        }
        roll_back_held_lock_commands(client, &dropped_inputs);
    }

    /// Apply the attach answer of a new link, at `current_uptime`, to the list.
    /// `last_taken_request_id` is the last input the session took, or `None`
    /// when the session has no record of this viewer.
    ///
    /// The inputs the session took leave the list. When the oldest input left is
    /// recent and the list never went past its limit, each sent input goes up
    /// again under a new number, and [`send_offline_hold`](Self::send_offline_hold)
    /// sends the rest. Otherwise the whole list is lost.
    ///
    /// `client` waits for the last lock command that goes up again, and for no
    /// other: the first frame of the new link sets the lock mode.
    pub(super) fn send_untaken_inputs(
        &mut self,
        client: &mut Client,
        last_taken_request_id: Option<u64>,
        current_uptime: Option<MachineUptime>,
    ) {
        if let Some(last_taken_request_id) = last_taken_request_id {
            remove_taken_inputs(&mut self.untaken_inputs, last_taken_request_id);
            self.next_request_id = self.next_request_id.max(last_taken_request_id + 1);
        }
        let oldest_typed_at = match (self.untaken_inputs.front(), &self.offline_hold) {
            (Some(untaken_input), _) => Some(untaken_input.typed_at),
            (None, Some(offline_hold)) => offline_hold.typed_times.first().copied(),
            (None, None) => None,
        };
        let is_list_recent =
            oldest_typed_at.is_none_or(|typed_at| is_input_recent(typed_at, current_uptime));
        client.set_pending_lock_command_id(None);
        let untaken_inputs = std::mem::take(&mut self.untaken_inputs);
        if last_taken_request_id.is_none() || !is_list_recent || self.offline_hold.is_none() {
            for untaken_input in &untaken_inputs {
                self.lost_input
                    .add_request(&untaken_input.client_request.request_kind);
            }
            if let Some(offline_hold) = self.offline_hold.take() {
                for held_input in &offline_hold.held_inputs {
                    self.lost_input.add_held_input(held_input);
                }
                roll_back_held_lock_commands(client, &offline_hold.held_inputs);
                client.set_pending_lock_command_id(None);
            }
            return;
        }
        for untaken_input in untaken_inputs {
            let mut request_kind = Arc::unwrap_or_clone(untaken_input.client_request).request_kind;
            remove_input_numbers(&mut request_kind);
            if let Some(lock_command_id) = find_lock_command_id(&request_kind) {
                client.set_pending_lock_command_id(Some(lock_command_id));
            }
            self.held_input_typed_at = Some(untaken_input.typed_at);
            self.send_request(request_kind);
        }
        self.held_input_typed_at = None;
    }

    /// Send the input held while no link stood, oldest first
    /// ([`send_held_input`](Self::send_held_input)), then post what the time
    /// with no link lost ([`report_lost_input`](Self::report_lost_input)).
    pub(super) fn send_offline_hold(&mut self, client: &mut Client) {
        if let Some(offline_hold) = self.offline_hold.take() {
            for (held_input, typed_at) in offline_hold
                .held_inputs
                .into_iter()
                .zip(offline_hold.typed_times)
            {
                self.held_input_typed_at = Some(typed_at);
                self.send_held_input(client, held_input);
            }
            self.held_input_typed_at = None;
        }
        self.report_lost_input(client);
    }

    /// Take what a frame says about this viewer's input: the last input the
    /// session took, and how many times it refused input on this link. Returns
    /// whether the frame names a new refusal.
    ///
    /// On a new refusal, each input the session did not take is lost. The
    /// session gets the answer that makes it take input again, and `client`
    /// stops waiting for a lost lock command.
    pub(super) fn take_input_report(
        &mut self,
        client: &mut Client,
        last_taken_request_id: u64,
        input_refusal_count: u64,
    ) -> bool {
        remove_taken_inputs(&mut self.untaken_inputs, last_taken_request_id);
        if input_refusal_count == self.answered_input_refusal_count {
            return false;
        }
        self.answered_input_refusal_count = input_refusal_count;
        for untaken_input in std::mem::take(&mut self.untaken_inputs) {
            self.lost_input
                .add_request(&untaken_input.client_request.request_kind);
        }
        self.send_request(IpcRequestKind::AcceptInputAfterRefusal {
            input_refusal_count,
        });
        client.set_pending_lock_command_id(None);
        self.report_lost_input(client);
        true
    }

    /// Post one `Warning` that names the lost input, such as `12 keys did not
    /// reach desk`, and start the check of the line when a pane misses input
    /// ([`start_line_check`](Self::start_line_check)). Does nothing when no
    /// input was lost.
    pub(super) fn report_lost_input(&mut self, client: &mut Client) {
        let lost_input = std::mem::take(&mut self.lost_input);
        if lost_input.has_pane_input {
            self.start_line_check();
        }
        if let Some(lost_counts) = lost_input.format_counts() {
            client.post_core_notification(
                NotificationSeverity::Warning,
                &format!("{lost_counts} did not reach {}.", self.get_session_place()),
                NonZeroU32::MIN,
                SystemTime::now(),
            );
        }
    }

    /// Where the session runs, as a notice names it: the server's name or
    /// address, such as `desk`, or the session's name on this machine.
    pub(super) fn get_session_place(&self) -> &str {
        self.server_label.as_deref().unwrap_or(&self.session_name)
    }
}

/// The command id of the `SetLockMode` that `request_kind` carries, or `None`
/// for any other request.
fn find_lock_command_id(request_kind: &IpcRequestKind) -> Option<CommandId> {
    match request_kind {
        IpcRequestKind::SubmitCommand {
            command_envelope, ..
        } if matches!(command_envelope.command, Command::SetLockMode(_)) => {
            Some(command_envelope.command_id)
        }
        _ => None,
    }
}
