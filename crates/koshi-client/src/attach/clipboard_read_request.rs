//! Clipboard read requests a session sends this terminal
//! (`SessionEvent::ClipboardReadRequested`): the question the person answers
//! and the read of this machine's clipboard.
//!
//! 1. A request is refused while this terminal does not allow the server to
//!    act on it, or while another request is in progress. A local session may
//!    send requests; a remote session needs `can_server_act_on_viewer`.
//! 2. The terminal reads its clipboard. When the text matches the last text
//!    this terminal wrote for a pane copy, the terminal answers with the text
//!    without asking.
//! 3. Otherwise the terminal asks `Allow once` or `Deny`. The whole request
//!    has a 90 second deadline. The question waits 30 seconds. A denial,
//!    timeout or lost connection answers a refusal.
//! 4. `Allow once` reads the clipboard again and answers with the text or a
//!    read failure.
use super::{Home, Incoming, Uplink};
use crate::{Client, ClipboardReadAnswer};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use koshi_core::clipboard::filter_clipboard_targets;
use koshi_core::ids::PaneId;
use koshi_ipc::protocol::{ClipboardReadOutcome, ClipboardReadRefusal, IpcRequestKind};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The time one clipboard read step waits: a worker read or a question.
const CLIPBOARD_READ_STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest time a clipboard read request may run from arrival to answer.
const CLIPBOARD_READ_TOTAL_TIMEOUT: Duration = Duration::from_secs(90);

/// The clipboard read requests of one attachment.
pub(super) struct ClipboardReadRequests {
    /// The attach loop's incoming channel, for clipboard read worker threads.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// The connection whose requests this manager tracks.
    connection_index: Option<u64>,
    /// Whether this terminal currently handles clipboard read requests.
    can_receive_clipboard_reads: bool,
    /// Requests waiting for a read or for the person's answer.
    pending_by_request_id: BTreeMap<u64, PendingClipboardRead>,
    /// How many clipboard read worker threads are running.
    active_reader_count: usize,
    /// Hash of the last clipboard text this terminal wrote for a pane copy.
    last_session_clipboard_hash: Option<[u8; 32]>,
}

/// One clipboard read request still in progress.
struct PendingClipboardRead {
    /// The connection the request arrived on.
    connection_index: u64,
    /// The instant this request removes itself and answers a timeout.
    request_deadline: Instant,
    /// What the request is doing now.
    stage: ClipboardReadStage,
}

/// What one clipboard read request is doing now.
enum ClipboardReadStage {
    /// Comparing the clipboard text with the last pane copy.
    Comparing {
        /// The pane that asked.
        pane_id: PaneId,
        /// The server name the question names.
        server_reference: String,
    },
    /// Waiting for the person's answer.
    WaitingAnswer {
        /// The instant the question removes itself.
        question_deadline: Instant,
    },
    /// Reading the clipboard after the person allowed it.
    ReadingAllowed,
}

impl ClipboardReadRequests {
    /// A manager whose read workers send their results on `incoming_sender`.
    pub(super) fn new(incoming_sender: mpsc::SyncSender<Incoming>) -> Self {
        ClipboardReadRequests {
            incoming_sender,
            connection_index: None,
            can_receive_clipboard_reads: false,
            pending_by_request_id: BTreeMap::new(),
            active_reader_count: 0,
            last_session_clipboard_hash: None,
        }
    }

    /// Record whether this terminal handles clipboard read requests for
    /// `connection_index`. A changed connection drops every pending request
    /// and sends nothing on the new connection. A revoked permission refuses
    /// waiters and removes every question.
    pub(super) fn update_viewer_access(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        connection_index: u64,
        can_receive_clipboard_reads: bool,
    ) {
        let did_connection_change = self
            .connection_index
            .is_some_and(|old_connection_index| old_connection_index != connection_index);
        let did_permission_revoke =
            self.can_receive_clipboard_reads && !can_receive_clipboard_reads;
        let did_access_change = did_connection_change
            || self.can_receive_clipboard_reads != can_receive_clipboard_reads;
        if did_access_change {
            self.connection_index = Some(connection_index);
            self.can_receive_clipboard_reads = can_receive_clipboard_reads;
        }
        if did_connection_change {
            self.last_session_clipboard_hash = None;
        }
        if !did_connection_change && !did_permission_revoke {
            return;
        }
        let should_answer_old_connection = !did_connection_change;
        for (clipboard_read_request_id, _) in std::mem::take(&mut self.pending_by_request_id) {
            client.remove_clipboard_read_request_notification(clipboard_read_request_id);
            if should_answer_old_connection {
                send_clipboard_read_refusal(
                    uplink,
                    clipboard_read_request_id,
                    ClipboardReadRefusal::Denied,
                );
            }
        }
    }

    /// Refuse every pending request as denied, remove every question, and keep
    /// the last session clipboard copy recorded.
    pub(super) fn reset_clipboard_reads(&mut self, uplink: &mut Uplink, client: &mut Client) {
        for (clipboard_read_request_id, _) in std::mem::take(&mut self.pending_by_request_id) {
            client.remove_clipboard_read_request_notification(clipboard_read_request_id);
            send_clipboard_read_refusal(
                uplink,
                clipboard_read_request_id,
                ClipboardReadRefusal::Denied,
            );
        }
    }

    /// Remove every question, drop every pending request without an answer,
    /// and forget the last session clipboard copy.
    pub(super) fn drop_clipboard_reads(&mut self, client: &mut Client) {
        for (clipboard_read_request_id, _) in std::mem::take(&mut self.pending_by_request_id) {
            client.remove_clipboard_read_request_notification(clipboard_read_request_id);
        }
        self.last_session_clipboard_hash = None;
    }

    /// Record the text of one session-written clipboard copy, or `None` when
    /// the copy's text cannot be decoded.
    pub(super) fn record_session_clipboard_copy(&mut self, clipboard_text: Option<&str>) {
        self.last_session_clipboard_hash = clipboard_text.map(hash_clipboard_text);
    }

    /// Start one clipboard read request for `pane_id`.
    pub(super) fn take_clipboard_read_request(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        home: &Home,
        connection_index: u64,
        clipboard_read_request_id: u64,
        pane_id: PaneId,
    ) {
        let can_receive_clipboard_reads = can_home_receive_clipboard_reads(
            home,
            uplink.sent_viewer_consent.can_server_act_on_viewer,
        );
        self.update_viewer_access(
            uplink,
            client,
            connection_index,
            can_receive_clipboard_reads,
        );
        if self
            .pending_by_request_id
            .contains_key(&clipboard_read_request_id)
        {
            return;
        }
        if !can_receive_clipboard_reads {
            send_clipboard_read_refusal(
                uplink,
                clipboard_read_request_id,
                ClipboardReadRefusal::Denied,
            );
            return;
        }
        if !self.pending_by_request_id.is_empty() || self.active_reader_count > 0 {
            send_clipboard_read_refusal(
                uplink,
                clipboard_read_request_id,
                ClipboardReadRefusal::ReadingInProgress,
            );
            return;
        }
        let server_reference = match home {
            Home::Remote { server_address, .. } => {
                koshi_link::remote_client::find_saved_server_at_address(server_address)
                    .ok()
                    .and_then(|saved_server| saved_server.server_name)
                    .unwrap_or_else(|| server_address.clone())
            }
            Home::Local { .. } => "this machine".to_owned(),
        };
        let now = Instant::now();
        let request_deadline = now + CLIPBOARD_READ_TOTAL_TIMEOUT;
        self.pending_by_request_id.insert(
            clipboard_read_request_id,
            PendingClipboardRead {
                connection_index,
                request_deadline,
                stage: ClipboardReadStage::Comparing {
                    pane_id,
                    server_reference,
                },
            },
        );
        let read_deadline = now + CLIPBOARD_READ_STEP_TIMEOUT;
        if !self.spawn_clipboard_read(connection_index, clipboard_read_request_id, read_deadline) {
            self.pending_by_request_id
                .remove(&clipboard_read_request_id);
            send_clipboard_read_refusal(
                uplink,
                clipboard_read_request_id,
                ClipboardReadRefusal::ReadFailed,
            );
        }
    }

    /// Handle the result of one clipboard read worker.
    pub(super) fn handle_clipboard_read_finished(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        connection_index: u64,
        clipboard_read_request_id: u64,
        outcome: ClipboardReadOutcome,
        now: Instant,
    ) {
        self.active_reader_count = self.active_reader_count.saturating_sub(1);
        let Some(pending) = self.pending_by_request_id.get(&clipboard_read_request_id) else {
            return;
        };
        if pending.connection_index != connection_index {
            return;
        }
        if self.connection_index != Some(connection_index) {
            self.pending_by_request_id
                .remove(&clipboard_read_request_id);
            return;
        }
        let request_deadline = pending.request_deadline;
        if now >= request_deadline {
            self.pending_by_request_id
                .remove(&clipboard_read_request_id);
            client.remove_clipboard_read_request_notification(clipboard_read_request_id);
            send_clipboard_read_refusal(
                uplink,
                clipboard_read_request_id,
                ClipboardReadRefusal::TimedOut,
            );
            return;
        }
        let ClipboardReadStage::Comparing {
            pane_id,
            server_reference,
        } = &pending.stage
        else {
            if let ClipboardReadStage::ReadingAllowed = pending.stage {
                self.pending_by_request_id
                    .remove(&clipboard_read_request_id);
                send_clipboard_read_outcome(uplink, clipboard_read_request_id, outcome);
            }
            return;
        };
        let pane_id = *pane_id;
        let server_reference = server_reference.clone();
        match outcome {
            ClipboardReadOutcome::Text { clipboard_text } => {
                if self.is_matching_session_copy(&clipboard_text) {
                    self.pending_by_request_id
                        .remove(&clipboard_read_request_id);
                    send_clipboard_read_outcome(
                        uplink,
                        clipboard_read_request_id,
                        ClipboardReadOutcome::Text { clipboard_text },
                    );
                    return;
                }
                client.post_clipboard_read_request_notification(
                    pane_id,
                    &server_reference,
                    clipboard_read_request_id,
                    std::time::SystemTime::now(),
                );
                if let Some(pending) = self
                    .pending_by_request_id
                    .get_mut(&clipboard_read_request_id)
                {
                    pending.stage = ClipboardReadStage::WaitingAnswer {
                        question_deadline: (now + CLIPBOARD_READ_STEP_TIMEOUT)
                            .min(request_deadline),
                    };
                }
            }
            ClipboardReadOutcome::Refused { refusal } => {
                self.pending_by_request_id
                    .remove(&clipboard_read_request_id);
                send_clipboard_read_refusal(uplink, clipboard_read_request_id, refusal);
            }
        }
    }

    /// Apply the answers the person gave to clipboard read questions.
    pub(super) fn apply_clipboard_read_answers(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        now: Instant,
    ) {
        for (clipboard_read_request_id, clipboard_read_answer) in
            client.take_clipboard_read_answers()
        {
            let Some(pending) = self.pending_by_request_id.get(&clipboard_read_request_id) else {
                continue;
            };
            if !matches!(pending.stage, ClipboardReadStage::WaitingAnswer { .. }) {
                continue;
            }
            client.remove_clipboard_read_request_notification(clipboard_read_request_id);
            let connection_index = pending.connection_index;
            let request_deadline = pending.request_deadline;
            let is_current_connection = connection_index == self.connection_index.unwrap_or(0);
            self.pending_by_request_id
                .remove(&clipboard_read_request_id);
            if !is_current_connection || clipboard_read_answer == ClipboardReadAnswer::Deny {
                send_clipboard_read_refusal(
                    uplink,
                    clipboard_read_request_id,
                    ClipboardReadRefusal::Denied,
                );
                continue;
            }
            if now >= request_deadline {
                send_clipboard_read_refusal(
                    uplink,
                    clipboard_read_request_id,
                    ClipboardReadRefusal::TimedOut,
                );
                continue;
            }
            let read_deadline = (now + CLIPBOARD_READ_STEP_TIMEOUT).min(request_deadline);
            if !self.spawn_clipboard_read(
                connection_index,
                clipboard_read_request_id,
                read_deadline,
            ) {
                send_clipboard_read_refusal(
                    uplink,
                    clipboard_read_request_id,
                    ClipboardReadRefusal::ReadFailed,
                );
                continue;
            }
            self.pending_by_request_id.insert(
                clipboard_read_request_id,
                PendingClipboardRead {
                    connection_index,
                    request_deadline,
                    stage: ClipboardReadStage::ReadingAllowed,
                },
            );
        }
    }

    /// Refuse clipboard read requests whose question or whole request deadline
    /// passed.
    pub(super) fn expire_clipboard_reads(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        now: Instant,
    ) {
        let expired_request_ids: Vec<u64> = self
            .pending_by_request_id
            .iter()
            .filter(|(_, pending)| {
                pending.request_deadline <= now
                    || matches!(
                        pending.stage,
                        ClipboardReadStage::WaitingAnswer { question_deadline: deadline }
                            if deadline <= now
                    )
            })
            .map(|(clipboard_read_request_id, _)| *clipboard_read_request_id)
            .collect();
        for clipboard_read_request_id in expired_request_ids {
            self.pending_by_request_id
                .remove(&clipboard_read_request_id);
            client.remove_clipboard_read_request_notification(clipboard_read_request_id);
            send_clipboard_read_refusal(
                uplink,
                clipboard_read_request_id,
                ClipboardReadRefusal::TimedOut,
            );
        }
    }

    /// The next instant a clipboard read or question expires.
    pub(super) fn compute_next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.pending_by_request_id
            .values()
            .map(|pending| {
                let request_wait = pending.request_deadline.saturating_duration_since(now);
                match pending.stage {
                    ClipboardReadStage::WaitingAnswer { question_deadline } => {
                        request_wait.min(question_deadline.saturating_duration_since(now))
                    }
                    ClipboardReadStage::Comparing { .. } | ClipboardReadStage::ReadingAllowed => {
                        request_wait
                    }
                }
            })
            .min()
    }

    /// Start one host clipboard reader and deliver its result to the loop.
    /// Returns `false` when the reader thread cannot start.
    fn spawn_clipboard_read(
        &mut self,
        connection_index: u64,
        clipboard_read_request_id: u64,
        deadline: Instant,
    ) -> bool {
        let incoming_sender = self.incoming_sender.clone();
        let did_start = thread::Builder::new()
            .name("koshi-clipboard-read".to_owned())
            .spawn(move || {
                let outcome = match koshi_host::clipboard_reader::read_clipboard_text(deadline) {
                    Ok(clipboard_text) => ClipboardReadOutcome::Text { clipboard_text },
                    Err(clipboard_read_error) => {
                        let refusal = match clipboard_read_error {
                            #[cfg(unix)]
                            koshi_host::clipboard_reader::ClipboardReadError::TimedOut => {
                                ClipboardReadRefusal::TimedOut
                            }
                            _ => ClipboardReadRefusal::ReadFailed,
                        };
                        ClipboardReadOutcome::Refused { refusal }
                    }
                };
                let _ = incoming_sender.send(Incoming::ClipboardReadFinished {
                    connection_index,
                    clipboard_read_request_id,
                    outcome,
                });
            })
            .is_ok();
        if did_start {
            self.active_reader_count += 1;
        }
        did_start
    }

    /// Whether `clipboard_text` is the last text this terminal wrote for a
    /// pane copy.
    fn is_matching_session_copy(&self, clipboard_text: &str) -> bool {
        let Some(last_session_clipboard_hash) = self.last_session_clipboard_hash else {
            return false;
        };
        hash_clipboard_text(clipboard_text) == last_session_clipboard_hash
    }
}

/// Whether `home` may handle clipboard read requests when the session has
/// `can_server_act_on_viewer` permission.
pub(super) fn can_home_receive_clipboard_reads(
    home: &Home,
    can_server_act_on_viewer: bool,
) -> bool {
    matches!(home, Home::Local { .. }) || can_server_act_on_viewer
}

/// The SHA-256 digest of `clipboard_text`.
fn hash_clipboard_text(clipboard_text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(clipboard_text.as_bytes());
    let digest = hasher.finalize();
    let mut hash = [0_u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

/// Record every OSC 52 clipboard copy in `bytes` as the last text this
/// terminal wrote for a pane copy.
pub(super) fn record_osc52_clipboard_copies(
    bytes: &[u8],
    clipboard_read_requests: &mut ClipboardReadRequests,
) {
    let mut remaining = bytes;
    while let Some(start_index) = find_bytes(remaining, b"\x1b]52;") {
        let after_prefix = &remaining[start_index + 5..];
        let Some(end_index) = find_osc52_end(after_prefix) else {
            return;
        };
        let sequence_body = &after_prefix[..end_index];
        let terminator_byte_count = if after_prefix.get(end_index) == Some(&0x07) {
            1
        } else {
            2
        };
        let mut header_parts = sequence_body.splitn(2, |byte| *byte == b';');
        let Some(targets) = header_parts.next() else {
            remaining = &after_prefix[end_index + terminator_byte_count..];
            continue;
        };
        let Some(payload) = header_parts.next() else {
            remaining = &after_prefix[end_index + terminator_byte_count..];
            continue;
        };
        let clipboard_targets = filter_clipboard_targets(targets);
        let is_clipboard_copy =
            payload != b"?" && (clipboard_targets.is_empty() || clipboard_targets.contains('c'));
        if is_clipboard_copy {
            let clipboard_text = BASE64_STANDARD
                .decode(payload)
                .ok()
                .and_then(|payload_bytes| String::from_utf8(payload_bytes).ok());
            clipboard_read_requests.record_session_clipboard_copy(clipboard_text.as_deref());
        }
        remaining = &after_prefix[end_index + terminator_byte_count..];
    }
}

/// The index of the first byte sequence `needle` in `haystack`.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The index where the OSC 52 body that starts at `bytes` ends: before BEL or
/// ESC `\`.
fn find_osc52_end(bytes: &[u8]) -> Option<usize> {
    bytes.iter().enumerate().find_map(|(index, byte)| {
        if *byte == 0x07 || (*byte == 0x1b && bytes.get(index + 1) == Some(&b'\\')) {
            Some(index)
        } else {
            None
        }
    })
}

/// Send the outcome of one clipboard read request to the session.
fn send_clipboard_read_outcome(
    uplink: &mut Uplink,
    clipboard_read_request_id: u64,
    outcome: ClipboardReadOutcome,
) {
    uplink.send_request(IpcRequestKind::ClipboardReadAnswer {
        clipboard_read_request_id,
        outcome,
    });
}

/// Send a refusal for one clipboard read request to the session.
fn send_clipboard_read_refusal(
    uplink: &mut Uplink,
    clipboard_read_request_id: u64,
    refusal: ClipboardReadRefusal,
) {
    send_clipboard_read_outcome(
        uplink,
        clipboard_read_request_id,
        ClipboardReadOutcome::Refused { refusal },
    );
}

#[cfg(test)]
mod tests;
