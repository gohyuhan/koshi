//! The question before an Enter goes to a pane after typed input was lost.
//!
//! When input did not reach the session, the line at the pane's prompt can miss
//! a part. Example: `rm -rf /srv/` reached desk, `old-build` did not, and the
//! person goes on with `/cache`. From the loss on, an input that can run the
//! line is withheld: an Enter key, `Ctrl+j`, `Ctrl+o`, a paste with a line
//! break, and a binding that writes one. The question card asks, in the keymap
//! mode `send-enter-question`:
//!
//! - `core:send-enter` and a click on `[Send Enter]` send the withheld input,
//!   and no later input is withheld.
//! - `core:cancel-enter` and a click on `[Cancel]` drop it. The next Enter asks
//!   again.
//! - Any other key, binding, paste or click drops it too, and then acts as
//!   usual.
//!
//! `Ctrl+c` and `Ctrl+u` go to the pane and end the check: the pane has a new
//! line. The keys of one read after an Enter are withheld with it, and so is
//! each held input after a withheld one.

use koshi_core::command::Command;
use koshi_core::key::{ExtendedKeysMode, KeyInput};
use koshi_core::resolve::DispatchPlan;
use koshi_input::keyboard::encode_key_input;
use koshi_renderer::prompt_card::PromptCardKind;

use super::{roll_back_held_lock_commands, HeldInput, Uplink};
use crate::Client;

#[cfg(test)]
mod tests;

/// The bytes that run the line at a shell prompt: line feed, carriage return
/// and Ctrl-O.
const LINE_RUNNING_BYTES: [u8; 3] = [b'\n', b'\r', 0x0f];

/// The keys that give the pane a new line: Ctrl-C and Ctrl-U.
const LINE_DROPPING_KEY_BYTES: [&[u8]; 2] = [&[0x03], &[0x15]];

/// The check of the line at the pane's prompt.
#[derive(Debug, Default)]
pub(super) struct LineCheck {
    /// Whether an input that can run the line is withheld.
    pub(super) is_on: bool,
    /// The withheld inputs, oldest first. Not empty while the question card
    /// shows, and only then.
    withheld_inputs: Vec<HeldInput>,
}

/// The parts of one input, as the line check splits it.
#[derive(Debug, PartialEq, Eq)]
struct CheckedInput {
    /// What goes to the pane now.
    sent_input: Option<HeldInput>,
    /// What waits for the person's answer.
    withheld_input: Option<HeldInput>,
    /// Whether the input gives the pane a new line, which ends the check.
    is_line_dropped: bool,
}

/// The bytes a pane with no keyboard flags gets for `key_input`.
fn encode_plain_key_bytes(key_input: &KeyInput) -> Vec<u8> {
    encode_key_input(key_input, 0, false, ExtendedKeysMode::OnRequest)
}

/// Whether one of `input_bytes` runs the line at a shell prompt.
fn has_line_running_byte(input_bytes: &[u8]) -> bool {
    input_bytes
        .iter()
        .any(|input_byte| LINE_RUNNING_BYTES.contains(input_byte))
}

/// Whether `command` writes bytes to a pane.
pub(super) fn is_pane_input(command: &Command) -> bool {
    matches!(command, Command::WriteToPane(_))
}

/// Split `checked_input` at its first key that can run the line. A key that
/// drops the line before that ends the check, and the whole read goes to the
/// pane. A paste or a binding that can run the line is withheld whole.
///
/// Example: `ls`, Enter and `pwd` in one read send `ls`, and withhold Enter and
/// `pwd`.
fn split_checked_input(checked_input: HeldInput) -> CheckedInput {
    let is_withheld = match &checked_input {
        HeldInput::Keyboard {
            key_inputs,
            painted_input_pane_moved_by_others_count,
        } => {
            for (key_index, key_input) in key_inputs.iter().enumerate() {
                let key_bytes = encode_plain_key_bytes(key_input);
                if LINE_DROPPING_KEY_BYTES.contains(&key_bytes.as_slice()) {
                    return CheckedInput {
                        sent_input: Some(checked_input),
                        withheld_input: None,
                        is_line_dropped: true,
                    };
                }
                if has_line_running_byte(&key_bytes) {
                    let build_keyboard = |key_inputs: &[KeyInput]| HeldInput::Keyboard {
                        key_inputs: key_inputs.to_vec(),
                        painted_input_pane_moved_by_others_count:
                            *painted_input_pane_moved_by_others_count,
                    };
                    let (sent_key_inputs, withheld_key_inputs) = key_inputs.split_at(key_index);
                    return CheckedInput {
                        sent_input: (!sent_key_inputs.is_empty())
                            .then(|| build_keyboard(sent_key_inputs)),
                        withheld_input: Some(build_keyboard(withheld_key_inputs)),
                        is_line_dropped: false,
                    };
                }
            }
            false
        }
        HeldInput::Paste { pasted_text, .. } => has_line_running_byte(pasted_text.as_bytes()),
        HeldInput::FiredBinding {
            dispatch_plan: DispatchPlan::Command(command),
            ..
        } => match command.as_ref() {
            Command::WriteToPane(write_args) => has_line_running_byte(&write_args.pane_input_bytes),
            _ => false,
        },
        HeldInput::FiredBinding { .. } | HeldInput::LockCommand { .. } => false,
    };
    if is_withheld {
        CheckedInput {
            sent_input: None,
            withheld_input: Some(checked_input),
            is_line_dropped: false,
        }
    } else {
        CheckedInput {
            sent_input: Some(checked_input),
            withheld_input: None,
            is_line_dropped: false,
        }
    }
}

impl Uplink {
    /// Withhold each input that can run the line from now on.
    pub(super) fn start_line_check(&mut self) {
        self.line_check.is_on = true;
    }

    /// Check `checked_input`, which goes to a pane now, and return what goes up.
    /// With the check off, that is the whole input. A withheld part shows the
    /// question card on `client`, and every input checked while the card shows
    /// is withheld after it.
    pub(super) fn withhold_line_running_input(
        &mut self,
        client: &mut Client,
        checked_input: HeldInput,
    ) -> Option<HeldInput> {
        if !self.line_check.is_on {
            return Some(checked_input);
        }
        if !self.line_check.withheld_inputs.is_empty() {
            self.line_check.withheld_inputs.push(checked_input);
            return None;
        }
        let CheckedInput {
            sent_input,
            withheld_input,
            is_line_dropped,
        } = split_checked_input(checked_input);
        if is_line_dropped {
            self.line_check.is_on = false;
        }
        if let Some(withheld_input) = withheld_input {
            let card_kind = match withheld_input {
                HeldInput::Paste { .. } => PromptCardKind::SendPasteQuestion,
                _ => PromptCardKind::SendEnterQuestion,
            };
            self.line_check.withheld_inputs.push(withheld_input);
            client.set_prompt_card(
                card_kind,
                format!(
                    "Some keys did not reach {}. This line can miss a part.",
                    self.get_session_place()
                ),
            );
        }
        sent_input
    }

    /// Answer the question card: take it down, and send the withheld inputs in
    /// order when `should_send`, after which nothing is withheld. Otherwise drop
    /// them, and put back the lock mode a dropped lock binding changed. Does
    /// nothing while no input is withheld.
    pub(super) fn answer_send_enter_question(&mut self, client: &mut Client, should_send: bool) {
        if self.line_check.withheld_inputs.is_empty() {
            return;
        }
        client.clear_prompt_card();
        let withheld_inputs = std::mem::take(&mut self.line_check.withheld_inputs);
        if !should_send {
            roll_back_held_lock_commands(client, &withheld_inputs);
            return;
        }
        self.line_check.is_on = false;
        let mut withheld_inputs = withheld_inputs.into_iter();
        if let Some(checked_input) = withheld_inputs.next() {
            self.send_checked_input(client, checked_input);
        }
        for held_input in withheld_inputs {
            self.send_held_input(client, held_input);
        }
    }

    /// Whether an input waits for the person's answer to the question card.
    pub(super) fn is_input_withheld(&self) -> bool {
        !self.line_check.withheld_inputs.is_empty()
    }

    /// Drop the withheld inputs because the person typed `key_inputs` and did
    /// not answer the question. Keys that write no bytes to a pane, such as a
    /// release of the withheld Enter, leave the question up.
    pub(super) fn cancel_withheld_input_for_keys(
        &mut self,
        client: &mut Client,
        key_inputs: &[KeyInput],
    ) {
        if key_inputs
            .iter()
            .any(|key_input| !encode_plain_key_bytes(key_input).is_empty())
        {
            self.answer_send_enter_question(client, false);
        }
    }
}
