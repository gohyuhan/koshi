//! Clipboard writes: the copies koshi and the programs in its panes make.
//!
//! OSC 52 is the terminal escape that sets the clipboard. It travels to the
//! **outer terminal** — the program koshi itself runs in — which owns the real
//! clipboard. The payload is base64. Base64 carries every byte value.
//!
//! OSC 52 is the only clipboard koshi writes to. Three copies reach it:
//!
//! - koshi's own copy of a highlight goes to the client that made it
//!   (`Server::copy_to_clipboard`);
//! - an `OSC 52` copy that a program in a pane writes goes to the client the
//!   session records as the pane's operator (`Server::copy_pane_clipboard_to_clients`);
//! - a copy that a stand-in clipboard tool, such as `pbcopy`, hands the session
//!   goes to the pane's operator when that client is on another machine
//!   (`Server::route_clipboard_tool_copy`). A client on this machine takes the
//!   copy through the real clipboard tool.
//!
//! The operator of a pane is the client whose keys, paste, mouse button press,
//! or key-binding write last reached it. When the pane has no operator, a copy
//! goes to the one client attached to the pane's session. A pane whose session
//! holds no operator and no attached client, or holds several attached clients,
//! sends the copy to no terminal. The last two copies reach a client only while
//! `pane-clipboard-writes` allows writes.
//!
//! Example: a client on this machine types in pane 3, and a client on another
//! machine presses a mouse button in a program that reports mouse clicks in
//! pane 3. A `pbcopy` in pane 3 puts its text on the other machine's clipboard,
//! and the real local `pbcopy` also runs with the same input, so the local
//! clipboard changes when that tool succeeds.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use koshi_core::client::ClientOrigin;
use koshi_core::clipboard::filter_clipboard_targets;
use koshi_core::ids::{ClientId, PaneId};
use koshi_terminal::engine::ClipboardCopy;

use crate::runtime::bus::HostWrite;
use crate::server::Server;

/// The OSC 52 sequence that puts `copied_bytes` on the clipboard targets
/// `clipboard_targets`: `ESC ] 52 ; <clipboard_targets> ; <base64 of
/// copied_bytes> BEL`.
///
/// `"c"` and `hello` → `\x1b]52;c;aGVsbG8=\x07`. `""` and no bytes →
/// `\x1b]52;;\x07`.
#[must_use]
pub(crate) fn encode_osc52_copy(clipboard_targets: &str, copied_bytes: &[u8]) -> Vec<u8> {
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

impl Server {
    /// Queue the OSC 52 escape carrying `copied_text` for the target `c`, the
    /// clipboard, for `client_id`'s outer terminal, as
    /// [`queue_host_write`](Self::queue_host_write) states. An empty
    /// `copied_text` still queues the sequence. A copy that the client's
    /// waiting host writes refuse is skipped.
    pub(crate) fn copy_to_clipboard(&mut self, client_id: ClientId, copied_text: &str) {
        self.queue_host_write(
            client_id,
            &HostWrite::from_clipboard_copy("c", copied_text.as_bytes()),
        );
    }

    /// Queue each of `clipboard_copies`, the `OSC 52` copies the program in
    /// `pane_id` wrote, in order, for the client that takes a copy for that
    /// pane, as [`queue_host_write`](Self::queue_host_write) states. The copy
    /// goes to the pane's operator, or, with no operator, to the one client
    /// attached to the pane's session. It goes to no client when the pane's
    /// session has several attached clients and no operator, when the pane is
    /// gone, or when the client that would take it has no subscriber or its
    /// waiting host writes refuse the copy. Each other copy in
    /// `clipboard_copies` still goes to that client. A copy that
    /// `pane-clipboard-writes` does not allow, or that is longer than its
    /// `max-copy-bytes`, goes to no client ([`can_take_clipboard_tool_copy`]).
    ///
    /// Example: a client on this machine sets the pane's operator, then a
    /// client on another machine focuses the pane and the program copies
    /// `hi`: only the local client receives `ESC ] 52 ; c ; aGk= BEL`.
    pub(crate) fn copy_pane_clipboard_to_clients(
        &mut self,
        pane_id: PaneId,
        clipboard_copies: &[ClipboardCopy],
    ) {
        let Some((client_id, _)) = self.find_clipboard_copy_recipient(pane_id) else {
            return;
        };
        for clipboard_copy in clipboard_copies {
            if !self.can_take_clipboard_tool_copy(clipboard_copy.copied_bytes.len()) {
                continue;
            }
            let host_write = HostWrite::from_clipboard_copy(
                &clipboard_copy.clipboard_targets,
                &clipboard_copy.copied_bytes,
            );
            self.queue_host_write(client_id, &host_write);
        }
    }

    /// Route `copied_bytes`, a copy for `clipboard_targets` that a stand-in
    /// clipboard tool in `pane_id` hands the session, to the client that takes
    /// a copy for that pane when that client is on another machine, and return
    /// whether that terminal took the copy. A client on this machine takes a
    /// stand-in copy through the real clipboard tool. The tool runs the real
    /// clipboard tool with a copy that was not taken.
    ///
    /// `clipboard_targets` passes through [`filter_clipboard_targets`]. The
    /// client on another machine that takes the copy gets it as an OSC 52
    /// host write ([`queue_host_write`](Self::queue_host_write)).
    ///
    /// The terminal does not take the copy when:
    ///
    /// - `pane-clipboard-writes` does not allow writes, or the copy is longer
    ///   than its `max-copy-bytes`
    ///   ([`can_take_clipboard_tool_copy`](Self::can_take_clipboard_tool_copy));
    /// - the pane is gone, or its session has no client that takes a copy for
    ///   it ([`find_clipboard_copy_recipient`](Self::find_clipboard_copy_recipient));
    /// - the client that would take the copy is on this machine, has no
    ///   subscriber, its waiting host writes refuse the copy, or the wake
    ///   finds its receiver gone, which a client whose connection's writing
    ///   thread has ended matches.
    ///
    /// Example: two clients focus `pane_id`, one on this machine and one on
    /// another machine, and neither is its operator: the copy is not taken,
    /// and the real tool runs. When the client on the other machine typed in
    /// the pane before, only its terminal takes the copy, and the copy is not
    /// also sent to the local client. When the local client typed in the pane,
    /// the copy is not taken and the real tool runs.
    pub(crate) fn route_clipboard_tool_copy(
        &mut self,
        pane_id: PaneId,
        clipboard_targets: &str,
        copied_bytes: &[u8],
    ) -> bool {
        if !self.can_take_clipboard_tool_copy(copied_bytes.len()) {
            return false;
        }
        let Some((client_id, client_origin)) = self.find_clipboard_copy_recipient(pane_id) else {
            return false;
        };
        if !matches!(client_origin, ClientOrigin::Remote { .. }) {
            return false;
        }
        let host_write = HostWrite::from_clipboard_copy(
            &filter_clipboard_targets(clipboard_targets.as_bytes()),
            copied_bytes,
        );
        self.queue_host_write(client_id, &host_write)
    }

    /// Whether the terminal that takes a copy for `pane_id` takes a stand-in
    /// clipboard tool copy of `copied_byte_count` bytes when
    /// [`route_clipboard_tool_copy`](Self::route_clipboard_tool_copy) routes
    /// it: the session takes the copy
    /// ([`can_take_clipboard_tool_copy`](Self::can_take_clipboard_tool_copy)),
    /// and the pane has a client on another machine that takes a copy for it
    /// ([`find_clipboard_copy_recipient`](Self::find_clipboard_copy_recipient)).
    ///
    /// Example: one client on this machine and one on another machine focus
    /// `pane_id`, and the remote client typed in it: `true`. When the local
    /// client typed in it: `false`.
    pub(crate) fn can_route_clipboard_tool_copy(
        &self,
        pane_id: PaneId,
        copied_byte_count: usize,
    ) -> bool {
        self.can_take_clipboard_tool_copy(copied_byte_count)
            && matches!(
                self.find_clipboard_copy_recipient(pane_id),
                Some((_, ClientOrigin::Remote { .. }))
            )
    }

    /// Whether the session takes a stand-in clipboard tool copy of
    /// `copied_byte_count` bytes: `pane-clipboard-writes` allows writes, and
    /// `copied_byte_count` is at most its `max-copy-bytes`.
    pub(crate) fn can_take_clipboard_tool_copy(&self, copied_byte_count: usize) -> bool {
        let pane_clipboard_writes = self.config.pane_clipboard_writes;
        pane_clipboard_writes.should_allow_writes
            && copied_byte_count <= pane_clipboard_writes.maximum_copy_byte_count
    }

    /// The most decoded bytes one `OSC 52` copy of a pane may carry:
    /// `max-copy-bytes` while `pane-clipboard-writes` allows writes, and
    /// `None` while it does not.
    pub(crate) fn find_maximum_pane_copy_byte_count(&self) -> Option<usize> {
        let pane_clipboard_writes = self.config.pane_clipboard_writes;
        if !pane_clipboard_writes.should_allow_writes {
            return None;
        }
        Some(pane_clipboard_writes.maximum_copy_byte_count)
    }

    /// The client that takes a copy for `pane_id`, with its origin: its
    /// session's recorded operator of the pane, whether or not that client is
    /// still attached; or, with no operator recorded, the one client attached
    /// to the pane's session. `None` when the pane's session is gone, when the
    /// recorded operator is no longer a client of its session, or when the
    /// session holds no operator and zero or several attached clients.
    ///
    /// Example: a client typed in pane 3, then detached; pane 3's next copy
    /// has no recipient, so its terminal takes nothing. A pane that no client
    /// has written to in a session with two attached clients sends no copy.
    fn find_clipboard_copy_recipient(&self, pane_id: PaneId) -> Option<(ClientId, ClientOrigin)> {
        let session = self.get_session_for_pane(pane_id)?;
        if let Some(&operator_client_id) = self.last_operator_client_id_by_pane_id.get(&pane_id) {
            let operator_client = session.clients.get_client_by_id(operator_client_id)?;
            return Some((operator_client_id, operator_client.get_origin()));
        }
        let mut attached_clients = session.clients.list_attached_clients();
        let attached_client = attached_clients.next()?;
        if attached_clients.next().is_some() {
            return None;
        }
        Some((
            attached_client.get_client_id(),
            attached_client.get_origin(),
        ))
    }
}

/// The bytes a paste writes into a pane's PTY: `pasted_text` with every line break as
/// a carriage return, the byte the Enter key sends. `is_bracketed_paste_enabled` true wraps the
/// payload in the bracketed-paste markers `ESC [ 200 ~` … `ESC [ 201 ~`; the
/// caller sets it when the pane turned that mode on.
///
/// Every line-break spelling becomes ONE return: `\r\n`, `\n` and `\r` each
/// leave a single `\r`. `"a\r\nb"` gives `a\rb` unbracketed, and
/// `\x1b[200~a\rb\x1b[201~` bracketed. Every other byte of `pasted_text` reaches the
/// PTY unchanged, an `ESC [ 201 ~` spelled inside `pasted_text` included.
#[must_use]
pub(crate) fn build_paste_bytes(pasted_text: &str, is_bracketed_paste_enabled: bool) -> Vec<u8> {
    let normalized_paste_text = pasted_text.replace("\r\n", "\r").replace('\n', "\r");
    let mut paste_output_bytes = Vec::with_capacity(normalized_paste_text.len() + 12);
    if is_bracketed_paste_enabled {
        paste_output_bytes.extend_from_slice(b"\x1b[200~");
    }
    paste_output_bytes.extend_from_slice(normalized_paste_text.as_bytes());
    if is_bracketed_paste_enabled {
        paste_output_bytes.extend_from_slice(b"\x1b[201~");
    }
    paste_output_bytes
}

#[cfg(test)]
mod tests;
