//! Clipboard copies a session sends this terminal
//! (`SessionEvent::ClipboardCopyRequested`), and the write of each one.
//!
//! | This terminal | The clipboard target | Every other target |
//! |---|---|---|
//! | on macOS, in no ssh login and no koshi pane | `koshi_host::clipboard_writer` | `OSC 52` |
//! | everywhere else | `OSC 52` | `OSC 52` |
//!
//! `OSC 52` is the terminal escape that sets the clipboard. It goes to the
//! terminal koshi runs in. A copy for the clipboard goes through `OSC 52` on
//! macOS too when its bytes are not UTF-8, and when the write fails or takes 5
//! seconds. It then names `c`, or no target when the copy names none.
//!
//! A copy longer than [`MAX_HELD_COPY_BYTE_COUNT`] arrives as parts
//! ([`HeldCopyParts`]) and reaches no clipboard.
//!
//! One worker thread writes at a time. A copy for the clipboard that arrives
//! while it writes waits, and a newer one takes its place. Example: the copies
//! `one`, `two` and `three` arrive while `one` is written. `two` is never
//! written, and the clipboard ends with `three`.

use std::io::Write;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use koshi_core::clipboard::ClipboardTargets;

use super::Incoming;

/// The longest time one write of this machine's clipboard runs before it is
/// stopped.
const HOST_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The most bytes of one clipboard copy that the client holds and puts on a
/// clipboard: 67108864 (64 MiB).
pub(super) const MAX_HELD_COPY_BYTE_COUNT: usize = 64 * 1024 * 1024;

/// The bytes of every `ClipboardCopyPart` read on the current connection since
/// its last `ClipboardCopyRequested`.
///
/// Example: the parts `ab` and `cd`, then `ClipboardCopyRequested` `ef`, give
/// the copy `abcdef`. A part that takes the held bytes past
/// [`MAX_HELD_COPY_BYTE_COUNT`] drops every held byte, and the copy that the
/// next `ClipboardCopyRequested` ends gives no bytes.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HeldCopyParts {
    /// The bytes of the parts read, in order, at most
    /// [`MAX_HELD_COPY_BYTE_COUNT`].
    Held(Vec<u8>),
    /// A part took the copy past [`MAX_HELD_COPY_BYTE_COUNT`]. Later parts
    /// are dropped as they arrive.
    OverLimit,
}

impl Default for HeldCopyParts {
    fn default() -> Self {
        HeldCopyParts::Held(Vec::new())
    }
}

impl HeldCopyParts {
    /// Add `part_bytes` behind the held bytes. When the held bytes and
    /// `part_bytes` together are more than [`MAX_HELD_COPY_BYTE_COUNT`], drop
    /// every held byte and become [`HeldCopyParts::OverLimit`]. Changes nothing
    /// on [`HeldCopyParts::OverLimit`].
    pub(super) fn add_copy_part(&mut self, part_bytes: &[u8]) {
        let HeldCopyParts::Held(held_bytes) = self else {
            return;
        };
        if held_bytes.len() + part_bytes.len() > MAX_HELD_COPY_BYTE_COUNT {
            *self = HeldCopyParts::OverLimit;
            return;
        }
        held_bytes.extend_from_slice(part_bytes);
    }

    /// The whole copy that `last_bytes` ends: the held bytes, then
    /// `last_bytes`. `None` on [`HeldCopyParts::OverLimit`], and when the
    /// whole copy is longer than [`MAX_HELD_COPY_BYTE_COUNT`]. Leaves no held
    /// byte either way.
    pub(super) fn take_whole_copy(&mut self, last_bytes: Vec<u8>) -> Option<Vec<u8>> {
        let HeldCopyParts::Held(mut held_bytes) = std::mem::take(self) else {
            return None;
        };
        if held_bytes.is_empty() {
            return Some(last_bytes);
        }
        if held_bytes.len() + last_bytes.len() > MAX_HELD_COPY_BYTE_COUNT {
            return None;
        }
        held_bytes.extend_from_slice(&last_bytes);
        Some(held_bytes)
    }
}

/// Writes a text to this machine's clipboard by a deadline, and hands back
/// whether the clipboard took it.
pub(super) type HostClipboardWriter = fn(&str, Instant) -> bool;

/// The clipboard copies of one attachment.
pub(super) struct ClipboardCopies {
    /// The attach loop's incoming channel, which each worker thread wakes once
    /// its write ended.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// Writes this machine's clipboard; `None` where every copy goes through
    /// `OSC 52`.
    host_clipboard_writer: Option<HostClipboardWriter>,
    /// The write of this machine's clipboard that a worker thread runs.
    running_write: Option<RunningHostWrite>,
    /// The newest copy for the clipboard that arrived while a worker writes.
    waiting_copy: Option<WaitingCopy>,
}

/// One copy for this machine's clipboard that no worker writes yet.
struct WaitingCopy {
    /// The targets the copy names when it goes out as `OSC 52`: `c`, or empty
    /// when the copy names no target.
    fallback_targets: ClipboardTargets,
    /// The bytes of the copy.
    copied_bytes: Vec<u8>,
}

/// One write of this machine's clipboard that a worker thread runs.
struct RunningHostWrite {
    /// The [`WaitingCopy::fallback_targets`] of the copy.
    fallback_targets: ClipboardTargets,
    /// The text the worker writes.
    copied_text: Arc<String>,
    /// Takes what the [`HostClipboardWriter`] gave, once, before the worker
    /// wakes the loop. It disconnects when the worker ends without an answer.
    write_outcome_receiver: mpsc::Receiver<bool>,
}

impl ClipboardCopies {
    /// The copies of one attachment, written by `host_clipboard_writer` or
    /// through `OSC 52`.
    pub(super) fn new(
        incoming_sender: mpsc::SyncSender<Incoming>,
        host_clipboard_writer: Option<HostClipboardWriter>,
    ) -> Self {
        ClipboardCopies {
            incoming_sender,
            host_clipboard_writer,
            running_write: None,
            waiting_copy: None,
        }
    }

    /// Whether a worker thread writes this machine's clipboard.
    pub(super) fn is_writing(&self) -> bool {
        self.running_write.is_some()
    }

    /// Put `copied_bytes` on `clipboard_targets`. `OSC 52` goes to
    /// `terminal_writer`.
    ///
    /// Example: on macOS, `hi` for `cp` writes `ESC ] 52 ; p ; aGk= BEL` to
    /// the terminal and starts a worker that writes `hi` to the clipboard.
    pub(super) fn take_clipboard_copy(
        &mut self,
        terminal_writer: &mut impl Write,
        clipboard_targets: &ClipboardTargets,
        copied_bytes: Vec<u8>,
    ) {
        if self.host_clipboard_writer.is_none() || !has_clipboard_target(clipboard_targets) {
            write_osc52_copy(terminal_writer, clipboard_targets, &copied_bytes);
            return;
        }
        let other_targets = ClipboardTargets::from_target_bytes(
            clipboard_targets.as_str().replace('c', "").as_bytes(),
        );
        if !other_targets.as_str().is_empty() {
            write_osc52_copy(terminal_writer, &other_targets, &copied_bytes);
        }
        let fallback_targets = if clipboard_targets.as_str().is_empty() {
            ClipboardTargets::default()
        } else {
            ClipboardTargets::from_target_bytes(b"c")
        };
        self.waiting_copy = Some(WaitingCopy {
            fallback_targets,
            copied_bytes,
        });
        self.start_waiting_write(terminal_writer);
    }

    /// Wait for the write that runs, then for the one that waits. Each takes
    /// at most [`HOST_WRITE_TIMEOUT`].
    pub(super) fn finish_host_writes(&mut self, terminal_writer: &mut impl Write) {
        while self.is_writing() {
            self.settle_host_write(terminal_writer);
        }
    }

    /// Take the result of the running write, waiting for it when its worker
    /// still writes, then start the write that waits. A copy that failed goes
    /// to `terminal_writer` as `OSC 52` when no newer copy waits. Changes
    /// nothing when no write runs.
    pub(super) fn settle_host_write(&mut self, terminal_writer: &mut impl Write) {
        let Some(running_write) = self.running_write.take() else {
            return;
        };
        let has_written_clipboard = running_write.write_outcome_receiver.recv().unwrap_or(false);
        if self.waiting_copy.is_some() {
            self.start_waiting_write(terminal_writer);
        } else if !has_written_clipboard {
            write_osc52_copy(
                terminal_writer,
                &running_write.fallback_targets,
                running_write.copied_text.as_bytes(),
            );
        }
    }

    /// Start a worker thread for the copy that waits. Changes nothing while a
    /// worker writes and when no copy waits. A copy that is not UTF-8, and one
    /// whose thread does not start, goes to `terminal_writer` as `OSC 52`.
    fn start_waiting_write(&mut self, terminal_writer: &mut impl Write) {
        if self.is_writing() {
            return;
        }
        let (Some(host_clipboard_writer), Some(waiting_copy)) =
            (self.host_clipboard_writer, self.waiting_copy.take())
        else {
            return;
        };
        let fallback_targets = waiting_copy.fallback_targets;
        let copied_text = match String::from_utf8(waiting_copy.copied_bytes) {
            Ok(copied_text) => Arc::new(copied_text),
            Err(utf8_error) => {
                write_osc52_copy(terminal_writer, &fallback_targets, utf8_error.as_bytes());
                return;
            }
        };
        let (write_outcome_sender, write_outcome_receiver) = mpsc::channel();
        let incoming_sender = self.incoming_sender.clone();
        let worker_text = Arc::clone(&copied_text);
        let spawn_result = thread::Builder::new()
            .name("koshi-clipboard-write".to_owned())
            .spawn(move || {
                let write_deadline = Instant::now() + HOST_WRITE_TIMEOUT;
                let _ =
                    write_outcome_sender.send(host_clipboard_writer(&worker_text, write_deadline));
                let _ = incoming_sender.send(Incoming::HostClipboardWriteEnded);
            });
        if spawn_result.is_err() {
            write_osc52_copy(terminal_writer, &fallback_targets, copied_text.as_bytes());
            return;
        }
        self.running_write = Some(RunningHostWrite {
            fallback_targets,
            copied_text,
            write_outcome_receiver,
        });
    }
}

/// Whether a copy for `clipboard_targets` sets the clipboard: the targets hold
/// `c`, or none is named.
pub(super) fn has_clipboard_target(clipboard_targets: &ClipboardTargets) -> bool {
    clipboard_targets.as_str().is_empty() || clipboard_targets.as_str().contains('c')
}

/// The writer of this machine's clipboard: on macOS, when this process runs in
/// no ssh login and no koshi pane. `None` everywhere else.
pub(super) fn find_host_clipboard_writer() -> Option<HostClipboardWriter> {
    #[cfg(target_os = "macos")]
    if is_terminal_on_this_machine(|variable_name| std::env::var_os(variable_name).is_some()) {
        return Some(write_mac_clipboard);
    }
    None
}

/// Whether the terminal of this process shows on this machine's own screen:
/// `is_variable_set` finds none of `KOSHI_PANE_ID`, which koshi sets in a
/// pane, and `SSH_CONNECTION` and `SSH_TTY`, which `sshd` sets in a login.
#[cfg(any(target_os = "macos", test))]
fn is_terminal_on_this_machine(is_variable_set: impl Fn(&str) -> bool) -> bool {
    !["KOSHI_PANE_ID", "SSH_CONNECTION", "SSH_TTY"]
        .into_iter()
        .any(is_variable_set)
}

/// Write `copied_text` to this Mac's clipboard by `deadline`. A failure gives
/// `false` and one warning in the koshi log.
#[cfg(target_os = "macos")]
fn write_mac_clipboard(copied_text: &str, deadline: Instant) -> bool {
    match koshi_host::clipboard_writer::write_clipboard_text(copied_text, deadline) {
        Ok(()) => true,
        Err(write_error) => {
            tracing::warn!(%write_error, "could not write this machine's clipboard");
            false
        }
    }
}

/// Write `copied_bytes` for `clipboard_targets` to `terminal_writer` as
/// `OSC 52`, and flush it.
fn write_osc52_copy(
    terminal_writer: &mut impl Write,
    clipboard_targets: &ClipboardTargets,
    copied_bytes: &[u8],
) {
    let _ = terminal_writer.write_all(&encode_osc52_copy(clipboard_targets, copied_bytes));
    let _ = terminal_writer.flush();
}

/// The `OSC 52` sequence that puts `copied_bytes` on the clipboard targets
/// `clipboard_targets`: `ESC ] 52 ; <clipboard_targets> ; <base64 of
/// copied_bytes> BEL`.
///
/// `"c"` and `hello` → `\x1b]52;c;aGVsbG8=\x07`. `""` and no bytes →
/// `\x1b]52;;\x07`.
fn encode_osc52_copy(clipboard_targets: &ClipboardTargets, copied_bytes: &[u8]) -> Vec<u8> {
    let clipboard_targets = clipboard_targets.as_str();
    let base64_byte_count = copied_bytes.len().div_ceil(3) * 4;
    let mut osc52_sequence = String::with_capacity(
        "\x1b]52;".len() + clipboard_targets.len() + ";".len() + base64_byte_count + "\x07".len(),
    );
    osc52_sequence.push_str("\x1b]52;");
    osc52_sequence.push_str(clipboard_targets);
    osc52_sequence.push(';');
    STANDARD.encode_string(copied_bytes, &mut osc52_sequence);
    osc52_sequence.push('\x07');
    osc52_sequence.into_bytes()
}

#[cfg(test)]
mod tests;
