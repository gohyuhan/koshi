//! Clipboard writes: the copies koshi and the programs in its panes make.
//!
//! The session writes no clipboard. It sends each copy to one attached client
//! as a `ClipboardCopyRequested` event with the pane, the targets and the
//! bytes, and that client writes the clipboard of the machine it runs on.
//! Three copies travel this way:
//!
//! - koshi's own copy of a highlight goes to the client that made it
//!   (`Server::copy_to_clipboard`);
//! - an `OSC 52` copy that a program in a pane writes goes to the client the
//!   session records as the pane's operator (`Server::copy_pane_clipboard_to_clients`);
//! - a copy that a stand-in clipboard tool, such as `pbcopy`, hands the session
//!   goes to the pane's operator when that client is on another machine, or on
//!   this machine when the stand-in found no real clipboard tool
//!   (`Server::route_clipboard_tool_copy`). A client on this machine with a
//!   real clipboard tool takes the copy through that tool.
//!
//! The operator of a pane is the client whose keys, paste, mouse button press,
//! or key-binding write last reached it, with the label it carried when it
//! became the operator. When the pane has no operator, a copy goes to the one
//! client attached to the pane's session. A pane whose session holds no
//! operator and no attached client, or holds several attached clients, sends
//! the copy to no terminal. A pane copy whose session allows writes keeps its
//! text as the session's clipboard text when the targets include `c` and the
//! bytes are UTF-8. The last two copies reach a client only while
//! `pane-clipboard-writes` of the session and `allow-clipboard-writes` of the
//! client's terminal allow writes.
//!
//! Example: a client on this machine without a real `pbcopy` types in pane 3,
//! and a client on another machine presses a mouse button in a program that
//! reports mouse clicks in pane 3. A `pbcopy` in pane 3 puts its text on the
//! other machine's clipboard, and keeps the text in the session
//! for its read stand-ins. With a real local `pbcopy`, the real tool also runs
//! with the same input, and the local clipboard changes when that tool
//! succeeds.

use koshi_core::client::ClientOrigin;
use koshi_core::clipboard::filter_clipboard_targets;
use koshi_core::ids::{ClientId, PaneId};
use koshi_ipc::protocol::ClipboardCopyRefusal;
use koshi_terminal::engine::ClipboardCopy;

use crate::runtime::bus::HostWrite;
use crate::server::Server;

impl Server {
    /// Queue `copied_text`, copied in `pane_id` for the `Copy` command
    /// `copy_request_id` of `client_id`, for the target `c`, the clipboard,
    /// for that client, as [`queue_host_write`](Self::queue_host_write)
    /// states. An empty `copied_text` still queues the copy. A copy that the
    /// client's waiting host writes refuse is skipped.
    pub(crate) fn copy_to_clipboard(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        copied_text: String,
        copy_request_id: u64,
    ) {
        self.queue_host_write(
            client_id,
            HostWrite::from_clipboard_copy(
                pane_id,
                "c",
                copied_text.into_bytes(),
                Some(copy_request_id),
            ),
        );
    }

    /// Whether the terminal of `client_id` takes the copies that programs in
    /// panes make, as its last `ViewerConsent` says. A client that sent none
    /// takes them.
    fn can_program_write_client_clipboard(&self, client_id: ClientId) -> bool {
        self.viewer_consent_by_client_id
            .get(&client_id)
            .is_none_or(|viewer_consent| viewer_consent.can_server_write_clipboard)
    }

    /// Queue each of `clipboard_copies`, the `OSC 52` copies the program in
    /// `pane_id` wrote, in order, for the client that takes a copy for that
    /// pane, as [`queue_host_write`](Self::queue_host_write) states. The copy
    /// goes to the pane's operator, or, with no operator, to the one client
    /// attached to the pane's session. It goes to no client when the pane's
    /// session has several attached clients and no operator, when the pane is
    /// gone, or when the client that would take it has `allow-clipboard-writes`
    /// off, has no subscriber, or its waiting host writes refuse the copy.
    /// Each copy in `clipboard_copies` that the session takes is also kept as
    /// the session's clipboard text
    /// ([`record_pane_clipboard_text`](Self::record_pane_clipboard_text)).
    /// A copy that `pane-clipboard-writes` does not allow, or that is longer
    /// than its `max-copy-bytes`, goes to no client
    /// ([`can_take_clipboard_tool_copy`](Self::can_take_clipboard_tool_copy)).
    pub(crate) fn copy_pane_clipboard_to_clients(
        &mut self,
        pane_id: PaneId,
        clipboard_copies: Vec<ClipboardCopy>,
    ) {
        let recipient = match self.find_clipboard_copy_recipient(pane_id) {
            Ok(ClipboardCopyRecipient::Client { client_id, .. })
                if self.can_program_write_client_clipboard(client_id) =>
            {
                Some(client_id)
            }
            _ => None,
        };
        for clipboard_copy in clipboard_copies {
            if !self.can_take_clipboard_tool_copy(clipboard_copy.copied_bytes.len()) {
                continue;
            }
            self.record_pane_clipboard_text(
                pane_id,
                &clipboard_copy.clipboard_targets,
                &clipboard_copy.copied_bytes,
            );
            let Some(client_id) = recipient else {
                continue;
            };
            let host_write = HostWrite::from_clipboard_copy(
                pane_id,
                &clipboard_copy.clipboard_targets,
                clipboard_copy.copied_bytes,
                None,
            );
            self.queue_host_write(client_id, host_write);
        }
    }

    /// Route `copied_bytes`, a copy for `clipboard_targets` that a stand-in
    /// clipboard tool in `pane_id` hands the session, to the client that takes
    /// a copy for that pane. Returns `true` when the copy waits for the
    /// recipient's connection, and `false` when the recipient is on this
    /// machine with a real clipboard tool and the stand-in runs that tool with
    /// the copy.
    ///
    /// `clipboard_targets` passes through [`filter_clipboard_targets`]. A
    /// recipient on another machine, or on this machine when `has_local_clipboard_tool`
    /// is `false`, gets the copy as a host write
    /// ([`queue_host_write`](Self::queue_host_write)). A copy that the
    /// session takes is kept as the session's clipboard text
    /// ([`record_pane_clipboard_text`](Self::record_pane_clipboard_text)).
    ///
    /// # Errors
    /// The typed refusal that names why no copy was routed.
    pub(crate) fn route_clipboard_tool_copy(
        &mut self,
        pane_id: PaneId,
        clipboard_targets: &str,
        copied_bytes: Vec<u8>,
        has_local_clipboard_tool: bool,
    ) -> Result<bool, ClipboardCopyRefusal> {
        self.check_clipboard_copy_prepare(copied_bytes.len())?;
        self.record_pane_clipboard_text(pane_id, clipboard_targets, &copied_bytes);
        let (client_id, client_origin, client_label) =
            match self.find_clipboard_copy_recipient(pane_id)? {
                ClipboardCopyRecipient::Client {
                    client_id,
                    client_origin,
                    client_label,
                } => (client_id, client_origin, client_label),
                ClipboardCopyRecipient::OperatorLeft { client_label } => {
                    return Err(ClipboardCopyRefusal::OperatorLeft { client_label });
                }
                ClipboardCopyRecipient::NoReceivingTerminal => {
                    return Err(ClipboardCopyRefusal::NoReceivingTerminal);
                }
                ClipboardCopyRecipient::SeveralReceivingTerminals => {
                    return Err(ClipboardCopyRefusal::SeveralReceivingTerminals);
                }
            };
        if matches!(client_origin, ClientOrigin::Local { .. }) && has_local_clipboard_tool {
            return Ok(false);
        }
        if !self.can_program_write_client_clipboard(client_id) {
            return Err(ClipboardCopyRefusal::ViewerClipboardWritesDisabled { client_label });
        }
        let host_write = HostWrite::from_clipboard_copy(
            pane_id,
            &filter_clipboard_targets(clipboard_targets.as_bytes()),
            copied_bytes,
            None,
        );
        if self.queue_host_write(client_id, host_write) {
            Ok(true)
        } else {
            Err(ClipboardCopyRefusal::ReceivingTerminalRefused { client_label })
        }
    }

    /// Check whether the session takes a stand-in clipboard tool copy of
    /// `copied_byte_count` bytes for a [`Prepare`](koshi_ipc::protocol::IpcRequestKind::Prepare)
    /// request.
    ///
    /// # Errors
    /// [`ClipboardCopyRefusal::PaneClipboardWritesDisabled`] when writes are
    /// off, and [`ClipboardCopyRefusal::CopyTooLarge`] when the copy passes
    /// `max-copy-bytes`.
    pub(crate) fn check_clipboard_copy_prepare(
        &self,
        copied_byte_count: usize,
    ) -> Result<(), ClipboardCopyRefusal> {
        let pane_clipboard_writes = self.config.pane_clipboard_writes;
        if !pane_clipboard_writes.should_allow_writes {
            return Err(ClipboardCopyRefusal::PaneClipboardWritesDisabled);
        }
        if copied_byte_count > pane_clipboard_writes.maximum_copy_byte_count {
            return Err(ClipboardCopyRefusal::CopyTooLarge {
                maximum_copy_byte_count: pane_clipboard_writes.maximum_copy_byte_count,
            });
        }
        Ok(())
    }

    /// Whether the session takes a stand-in clipboard tool copy of
    /// `copied_byte_count` bytes: `pane-clipboard-writes` allows writes, and
    /// `copied_byte_count` is at most its `max-copy-bytes`.
    pub(crate) fn can_take_clipboard_tool_copy(&self, copied_byte_count: usize) -> bool {
        self.check_clipboard_copy_prepare(copied_byte_count).is_ok()
    }

    /// Keep `copied_bytes` as the clipboard text of the session that holds
    /// `pane_id`, when `clipboard_targets` names the clipboard and the bytes
    /// are UTF-8. The copy stays at most `max-copy-bytes`.
    fn record_pane_clipboard_text(
        &mut self,
        pane_id: PaneId,
        clipboard_targets: &str,
        copied_bytes: &[u8],
    ) {
        if !self.can_take_clipboard_tool_copy(copied_bytes.len()) {
            return;
        }
        let filtered_targets = filter_clipboard_targets(clipboard_targets.as_bytes());
        if !filtered_targets.contains('c') {
            return;
        }
        let Ok(clipboard_text) = std::str::from_utf8(copied_bytes) else {
            return;
        };
        let Some(session_id) = self
            .get_session_for_pane(pane_id)
            .map(|session| session.session_id)
        else {
            return;
        };
        self.kept_clipboard_text_by_session_id
            .insert(session_id, clipboard_text.to_owned());
    }

    /// The text of the last pane copy of the session that holds `pane_id`.
    pub(crate) fn find_kept_clipboard_text(&self, pane_id: PaneId) -> Option<String> {
        let session_id = self.get_session_for_pane(pane_id)?.session_id;
        self.kept_clipboard_text_by_session_id
            .get(&session_id)
            .cloned()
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

    /// Find the client that takes a copy for `pane_id`: its session's recorded
    /// operator, or, with no operator recorded, the one client attached to the
    /// pane's session.
    ///
    /// # Errors
    /// [`ClipboardCopyRefusal::PaneNotFound`] when the pane is gone.
    fn find_clipboard_copy_recipient(
        &self,
        pane_id: PaneId,
    ) -> Result<ClipboardCopyRecipient, ClipboardCopyRefusal> {
        let session = self
            .get_session_for_pane(pane_id)
            .ok_or(ClipboardCopyRefusal::PaneNotFound)?;
        if let Some(operator) = self.last_operator_by_pane_id.get(&pane_id) {
            let Some(operator_client) = session.clients.get_client_by_id(operator.client_id) else {
                return Ok(ClipboardCopyRecipient::OperatorLeft {
                    client_label: operator.client_label.clone(),
                });
            };
            return Ok(ClipboardCopyRecipient::Client {
                client_id: operator.client_id,
                client_origin: operator_client.get_origin(),
                client_label: operator_client.get_label().to_owned(),
            });
        }
        let mut attached_clients = session.clients.list_attached_clients();
        let Some(attached_client) = attached_clients.next() else {
            return Ok(ClipboardCopyRecipient::NoReceivingTerminal);
        };
        if attached_clients.next().is_some() {
            return Ok(ClipboardCopyRecipient::SeveralReceivingTerminals);
        }
        Ok(ClipboardCopyRecipient::Client {
            client_id: attached_client.get_client_id(),
            client_origin: attached_client.get_origin(),
            client_label: attached_client.get_label().to_owned(),
        })
    }
}

/// Who takes a copy for a pane.
enum ClipboardCopyRecipient {
    /// One client takes the copy.
    Client {
        /// The client's id.
        client_id: ClientId,
        /// Which machine the client runs on.
        client_origin: ClientOrigin,
        /// The client's label: `bob (laptop)`.
        client_label: String,
    },
    /// The recorded operator is no longer in its session.
    OperatorLeft {
        /// The label the operator carried.
        client_label: String,
    },
    /// No attached client can take the copy.
    NoReceivingTerminal,
    /// Several attached clients and no recorded operator.
    SeveralReceivingTerminals,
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
