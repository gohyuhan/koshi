//! Viewer open, clipboard read, and pane-link requests from pane commands.
//!
//! A pane command names a pane and, optionally, one receiving terminal. The
//! session checks that a receiving terminal may act, queues the request on that
//! terminal's event stream, and answers the caller when the terminal settles
//! or leaves.

use super::*;

use crate::runtime::event::SessionEnding;
use std::collections::btree_map;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use koshi_core::client::ClientOrigin;
use koshi_ipc::protocol::{
    ClipboardReadOutcome, ClipboardReadRefusal, IpcErrorCode, IpcErrorPayload, IpcResponse,
    IpcResult, PaneLink, ViewerConsent, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::transport::MAX_FRAME_BYTE_COUNT;

use crate::ipc_server::SESSION_RESTARTING_MESSAGE;

/// The longest time a clipboard read waits for the receiving terminal's answer.
const REMOTE_CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(100);

#[derive(Debug, Default)]
pub(crate) struct WaitingViewerRequests {
    next_open_on_viewer_request_id: u64,
    open_on_viewer_by_request_id: BTreeMap<u64, WaitingOpenOnViewer>,
    next_clipboard_read_request_id: u64,
    clipboard_read_by_request_id: BTreeMap<u64, WaitingClipboardRead>,
}

#[derive(Debug)]
struct WaitingOpenOnViewer {
    client_id: ClientId,
    failed_target: ViewerOpenTarget,
    response_sender: Sender<IpcResult>,
}

#[derive(Debug)]
struct WaitingClipboardRead {
    client_id: ClientId,
    response_sender: Option<Sender<IpcResult>>,
    osc52_pane_id: Option<PaneId>,
    clipboard_targets: String,
    kept_clipboard_text: Option<String>,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceivingRefusal {
    NoReceivingTerminal,
    Ambiguous,
    Denied,
    MissingAccess,
}

pub(crate) enum ReceivingChoice {
    Client(ClientId),
    Refused(ReceivingRefusal, Vec<ClientId>),
}

fn can_pane_command_use_viewer(caller_origin: ClientOrigin) -> bool {
    matches!(
        caller_origin,
        ClientOrigin::Local { is_same_user: true }
            | ClientOrigin::Remote {
                has_whole_machine_grant: true,
            }
    )
}

impl Server {
    pub(crate) fn open_on_viewer_on_receiving_client(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        targets: Vec<ViewerOpenTarget>,
        options: koshi_ipc::protocol::ViewerOpenOptions,
        response_sender: Sender<IpcResult>,
    ) {
        let Some(failed_target) = targets.first().cloned() else {
            let _ = response_sender.send(IpcResult::Error(IpcErrorPayload {
                code: IpcErrorCode::MalformedRequest,
                message: "an OpenOnViewer request names at least one target".to_owned(),
            }));
            return;
        };
        let refuse = |failed_target: ViewerOpenTarget, refusal: ViewerOpenRefusal| {
            let _ = response_sender.send(IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
                failed_target,
                refusal,
            }));
        };
        if self.event_bus.get_ending_notice().get_session_ending()
            == Some(SessionEnding::Restarting)
        {
            let _ = response_sender.send(IpcResult::Error(IpcErrorPayload {
                code: IpcErrorCode::Restarting,
                message: SESSION_RESTARTING_MESSAGE.to_owned(),
            }));
            return;
        }
        if self.get_session_for_pane(pane_id).is_none() {
            refuse(failed_target, ViewerOpenRefusal::NoReceivingTerminal);
            return;
        }
        if !can_pane_command_use_viewer(caller_origin) {
            refuse(failed_target, ViewerOpenRefusal::Denied);
            return;
        }
        if let Some(invalid_target) = targets.iter().find(|target| match target {
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                koshi_ipc::file_service::validate_path_names(path_names, cfg!(windows)).is_err()
            }
            ViewerOpenTarget::Url { .. } => false,
        }) {
            refuse(invalid_target.clone(), ViewerOpenRefusal::InvalidPathNames);
            return;
        }
        let receiving_client_id = match self.select_receiving_client(pane_id, receiving_client_id) {
            ReceivingChoice::Client(client_id) => client_id,
            ReceivingChoice::Refused(ReceivingRefusal::Ambiguous, candidate_client_ids) => {
                refuse(
                    failed_target,
                    ViewerOpenRefusal::AmbiguousReceivingTerminal {
                        candidate_client_ids,
                    },
                );
                return;
            }
            ReceivingChoice::Refused(ReceivingRefusal::Denied, _) => {
                refuse(failed_target, ViewerOpenRefusal::Denied);
                return;
            }
            ReceivingChoice::Refused(_, _) => {
                refuse(failed_target, ViewerOpenRefusal::NoReceivingTerminal);
                return;
            }
        };
        let receiving_origin = self
            .get_session_for_pane(pane_id)
            .and_then(|session| session.clients.get_client_by_id(receiving_client_id))
            .map(|client| client.get_origin());
        if receiving_origin == Some(ClientOrigin::Local { is_same_user: true }) {
            refuse(failed_target, ViewerOpenRefusal::HandledLocally);
            return;
        }
        let Some(subscriber_id) = self.find_subscriber_id_by_client_id(receiving_client_id) else {
            refuse(failed_target, ViewerOpenRefusal::NoReceivingTerminal);
            return;
        };
        let open_on_viewer_request_id = self.waiting_viewer_requests.next_open_on_viewer_request_id;
        self.waiting_viewer_requests.next_open_on_viewer_request_id += 1;
        if !self.event_bus.try_send_open_on_viewer_request(
            subscriber_id,
            open_on_viewer_request_id,
            pane_id,
            targets,
            options,
        ) {
            refuse(failed_target, ViewerOpenRefusal::NoReceivingTerminal);
            return;
        }
        self.waiting_viewer_requests
            .open_on_viewer_by_request_id
            .insert(
                open_on_viewer_request_id,
                WaitingOpenOnViewer {
                    client_id: receiving_client_id,
                    failed_target,
                    response_sender,
                },
            );
    }

    pub(crate) fn read_clipboard_on_receiving_client(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        clipboard_targets: String,
        response_sender: Sender<IpcResult>,
    ) {
        let _ = self.request_clipboard_read(
            caller_origin,
            pane_id,
            receiving_client_id,
            ClipboardReadReply {
                response_sender: Some(response_sender),
                osc52_pane_id: None,
            },
            clipboard_targets,
            false,
        );
    }

    pub(crate) fn read_clipboard_on_receiving_client_for_stand_in(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        clipboard_targets: String,
        response_sender: Sender<IpcResult>,
    ) {
        let _ = self.request_clipboard_read(
            caller_origin,
            pane_id,
            receiving_client_id,
            ClipboardReadReply {
                response_sender: Some(response_sender),
                osc52_pane_id: None,
            },
            clipboard_targets,
            true,
        );
    }

    pub(crate) fn read_clipboard_from_pane_output(
        &mut self,
        pane_id: PaneId,
        clipboard_targets: String,
    ) -> Option<Vec<u8>> {
        self.request_clipboard_read(
            ClientOrigin::Local { is_same_user: true },
            pane_id,
            None,
            ClipboardReadReply {
                response_sender: None,
                osc52_pane_id: Some(pane_id),
            },
            clipboard_targets,
            false,
        )
    }

    fn request_clipboard_read(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        reply: ClipboardReadReply,
        clipboard_targets: String,
        is_read_stand_in: bool,
    ) -> Option<Vec<u8>> {
        let ClipboardReadReply {
            response_sender,
            osc52_pane_id,
        } = reply;
        let kept_clipboard_text = if is_read_stand_in {
            self.find_kept_clipboard_text(pane_id)
        } else {
            None
        };
        let refused_outcome = |refusal: ClipboardReadRefusal| -> ClipboardReadOutcome {
            match &kept_clipboard_text {
                Some(clipboard_text) if should_use_kept_clipboard_text(&refusal) => {
                    ClipboardReadOutcome::Text {
                        clipboard_text: clipboard_text.clone(),
                    }
                }
                _ => ClipboardReadOutcome::Refused { refusal },
            }
        };
        let refuse = |refusal: ClipboardReadRefusal| -> Option<Vec<u8>> {
            refuse_immediate_clipboard_read(
                response_sender.as_ref(),
                osc52_pane_id,
                &clipboard_targets,
                refused_outcome(refusal),
            )
        };
        if self.event_bus.get_ending_notice().get_session_ending()
            == Some(SessionEnding::Restarting)
        {
            if let Some(response_sender) = response_sender {
                let _ = response_sender.send(IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::Restarting,
                    message: SESSION_RESTARTING_MESSAGE.to_owned(),
                }));
            }
            return osc52_pane_id.map(|_| {
                encode_osc52_read_reply(
                    &clipboard_targets,
                    &ClipboardReadOutcome::Refused {
                        refusal: ClipboardReadRefusal::TimedOut,
                    },
                )
            });
        }
        if self.get_session_for_pane(pane_id).is_none() {
            return refuse(ClipboardReadRefusal::NoReceivingTerminal);
        }
        if !can_pane_command_use_viewer(caller_origin) {
            return refuse(ClipboardReadRefusal::MissingAccess);
        }
        if !clipboard_targets.is_empty() && clipboard_targets != "c" {
            return refuse(ClipboardReadRefusal::UnsupportedSelection);
        }
        let receiving_client_id = match self.select_receiving_client(pane_id, receiving_client_id) {
            ReceivingChoice::Client(client_id) => client_id,
            ReceivingChoice::Refused(ReceivingRefusal::Denied, _) => {
                return refuse(ClipboardReadRefusal::Denied);
            }
            ReceivingChoice::Refused(ReceivingRefusal::MissingAccess, _) => {
                return refuse(ClipboardReadRefusal::MissingAccess);
            }
            ReceivingChoice::Refused(_, _) => {
                return refuse(ClipboardReadRefusal::NoReceivingTerminal);
            }
        };
        if self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .values()
            .any(|waiting| waiting.client_id == receiving_client_id)
        {
            return refuse(ClipboardReadRefusal::ReadingInProgress);
        }
        let Some(subscriber_id) = self.find_subscriber_id_by_client_id(receiving_client_id) else {
            return refuse(ClipboardReadRefusal::NoReceivingTerminal);
        };
        let clipboard_read_request_id = self.waiting_viewer_requests.next_clipboard_read_request_id;
        self.waiting_viewer_requests.next_clipboard_read_request_id += 1;
        if !self.event_bus.try_send_clipboard_read_request(
            subscriber_id,
            clipboard_read_request_id,
            pane_id,
        ) {
            return refuse(ClipboardReadRefusal::NoReceivingTerminal);
        }
        self.waiting_viewer_requests
            .clipboard_read_by_request_id
            .insert(
                clipboard_read_request_id,
                WaitingClipboardRead {
                    client_id: receiving_client_id,
                    response_sender,
                    osc52_pane_id,
                    clipboard_targets,
                    kept_clipboard_text,
                    deadline: Instant::now() + REMOTE_CLIPBOARD_READ_TIMEOUT,
                },
            );
        None
    }

    fn settle_clipboard_read(
        &mut self,
        response_sender: Option<&Sender<IpcResult>>,
        osc52_pane_id: Option<PaneId>,
        clipboard_targets: &str,
        kept_clipboard_text: Option<&str>,
        outcome: ClipboardReadOutcome,
    ) {
        let outcome = match (outcome, kept_clipboard_text) {
            (ClipboardReadOutcome::Refused { refusal }, Some(clipboard_text))
                if should_use_kept_clipboard_text(&refusal) =>
            {
                ClipboardReadOutcome::Text {
                    clipboard_text: clipboard_text.to_owned(),
                }
            }
            (outcome, _) => outcome,
        };
        if let Some(response_sender) = response_sender {
            let reply_outcome = fit_clipboard_read_outcome_in_reply_frame(outcome.clone());
            let _ = response_sender.send(IpcResult::ClipboardRead(reply_outcome));
        }
        if let Some(pane_id) = osc52_pane_id {
            self.write_osc52_read_reply(pane_id, clipboard_targets, &outcome);
        }
    }

    pub(crate) fn write_osc52_read_reply(
        &mut self,
        pane_id: PaneId,
        clipboard_targets: &str,
        outcome: &ClipboardReadOutcome,
    ) {
        let reply_bytes = encode_osc52_read_reply(clipboard_targets, outcome);
        self.write_osc52_read_reply_bytes(pane_id, &reply_bytes);
    }

    pub(crate) fn write_osc52_read_reply_bytes(&mut self, pane_id: PaneId, reply_bytes: &[u8]) {
        if let Err(write_error) = self
            .get_pty_backend()
            .write_pane_input(pane_id, reply_bytes)
        {
            tracing::warn!(
                %pane_id,
                %write_error,
                "the answer to a pane's clipboard read could not be written"
            );
        }
    }

    /// The earliest deadline of a clipboard read request that waits for an
    /// answer, or `None` when none waits.
    pub(crate) fn find_earliest_clipboard_read_deadline(&self) -> Option<Instant> {
        self.waiting_viewer_requests
            .clipboard_read_by_request_id
            .values()
            .map(|waiting| waiting.deadline)
            .min()
    }

    /// Answer every clipboard read request whose deadline is at or before
    /// `current_time` with [`ClipboardReadRefusal::TimedOut`].
    pub(crate) fn answer_overdue_clipboard_reads(&mut self, current_time: Instant) {
        let overdue_ids: Vec<u64> = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .iter()
            .filter(|(_, waiting)| waiting.deadline <= current_time)
            .map(|(request_id, _)| *request_id)
            .collect();
        for clipboard_read_request_id in overdue_ids {
            if let Some(waiting) = self
                .waiting_viewer_requests
                .clipboard_read_by_request_id
                .remove(&clipboard_read_request_id)
            {
                self.settle_clipboard_read(
                    waiting.response_sender.as_ref(),
                    waiting.osc52_pane_id,
                    &waiting.clipboard_targets,
                    waiting.kept_clipboard_text.as_deref(),
                    ClipboardReadOutcome::Refused {
                        refusal: ClipboardReadRefusal::TimedOut,
                    },
                );
            }
        }
    }

    pub(crate) fn select_receiving_client(
        &self,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
    ) -> ReceivingChoice {
        let Some(session) = self.get_session_for_pane(pane_id) else {
            return ReceivingChoice::Refused(ReceivingRefusal::NoReceivingTerminal, Vec::new());
        };
        if let Some(client_id) = receiving_client_id {
            let Some(client) = session.clients.get_client_by_id(client_id) else {
                return ReceivingChoice::Refused(ReceivingRefusal::NoReceivingTerminal, Vec::new());
            };
            return match self.find_viewer_receiving_block(client_id, client.get_origin()) {
                None => ReceivingChoice::Client(client_id),
                Some(ReceivingRefusal::MissingAccess) => {
                    ReceivingChoice::Refused(ReceivingRefusal::MissingAccess, Vec::new())
                }
                Some(refusal) => ReceivingChoice::Refused(refusal, Vec::new()),
            };
        }
        if let Some(last_typist_client_id) =
            self.last_typist_client_id_by_pane_id.get(&pane_id).copied()
        {
            if let Some(client) = session.clients.get_client_by_id(last_typist_client_id) {
                return match self
                    .find_viewer_receiving_block(last_typist_client_id, client.get_origin())
                {
                    None => ReceivingChoice::Client(last_typist_client_id),
                    Some(refusal) => ReceivingChoice::Refused(refusal, Vec::new()),
                };
            }
        }
        let eligible_client_ids: Vec<ClientId> = session
            .clients
            .list_attached_clients()
            .filter(|client| {
                self.find_viewer_receiving_block(client.get_client_id(), client.get_origin())
                    .is_none()
            })
            .map(|client| client.get_client_id())
            .collect();
        match eligible_client_ids.as_slice() {
            [] => ReceivingChoice::Refused(ReceivingRefusal::NoReceivingTerminal, Vec::new()),
            [client_id] => ReceivingChoice::Client(*client_id),
            _ => ReceivingChoice::Refused(ReceivingRefusal::Ambiguous, eligible_client_ids),
        }
    }

    fn find_viewer_receiving_block(
        &self,
        client_id: ClientId,
        client_origin: ClientOrigin,
    ) -> Option<ReceivingRefusal> {
        let viewer_consent = self
            .viewer_consent_by_client_id
            .get(&client_id)
            .copied()
            .unwrap_or(ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                should_show_system_notifications: false,
            });
        match client_origin {
            ClientOrigin::Local { is_same_user: true } => None,
            ClientOrigin::Local {
                is_same_user: false,
            } => Some(ReceivingRefusal::Denied),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            } => Some(ReceivingRefusal::MissingAccess),
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            } => {
                if viewer_consent.can_server_act_on_viewer {
                    None
                } else {
                    Some(ReceivingRefusal::Denied)
                }
            }
        }
    }

    pub(crate) fn answer_open_on_viewer(
        &mut self,
        client_id: ClientId,
        open_on_viewer_request_id: u64,
        outcome: ViewerOpenOutcome,
    ) {
        let waiting = match self
            .waiting_viewer_requests
            .open_on_viewer_by_request_id
            .entry(open_on_viewer_request_id)
        {
            btree_map::Entry::Occupied(waiting_request_entry)
                if waiting_request_entry.get().client_id == client_id =>
            {
                waiting_request_entry.remove()
            }
            _ => return,
        };
        let _ = waiting
            .response_sender
            .send(IpcResult::ViewerOpenResult(outcome));
    }

    pub(crate) fn answer_clipboard_read(
        &mut self,
        client_id: ClientId,
        clipboard_read_request_id: u64,
        outcome: ClipboardReadOutcome,
    ) {
        let waiting = match self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .entry(clipboard_read_request_id)
        {
            btree_map::Entry::Occupied(waiting_request_entry)
                if waiting_request_entry.get().client_id == client_id =>
            {
                waiting_request_entry.remove()
            }
            _ => return,
        };
        self.settle_clipboard_read(
            waiting.response_sender.as_ref(),
            waiting.osc52_pane_id,
            &waiting.clipboard_targets,
            waiting.kept_clipboard_text.as_deref(),
            outcome,
        );
    }

    pub(crate) fn note_viewer_request_client_departed(&mut self, client_id: ClientId) {
        let departed_open_requests: Vec<WaitingOpenOnViewer> = self
            .waiting_viewer_requests
            .open_on_viewer_by_request_id
            .extract_if(.., |_, waiting| waiting.client_id == client_id)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in departed_open_requests {
            let _ = waiting.response_sender.send(IpcResult::ViewerOpenResult(
                ViewerOpenOutcome::Refused {
                    failed_target: waiting.failed_target,
                    refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
                },
            ));
        }
        let departed_clipboard_reads: Vec<WaitingClipboardRead> = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .extract_if(.., |_, waiting| waiting.client_id == client_id)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in departed_clipboard_reads {
            self.settle_clipboard_read(
                waiting.response_sender.as_ref(),
                waiting.osc52_pane_id,
                &waiting.clipboard_targets,
                waiting.kept_clipboard_text.as_deref(),
                ClipboardReadOutcome::Refused {
                    refusal: ClipboardReadRefusal::ReceivingTerminalDisconnected,
                },
            );
        }
    }

    /// Refuse every waiting viewer open and clipboard request with
    /// [`ViewerOpenRefusal::ReceivingTerminalDisconnected`] or
    /// [`ClipboardReadRefusal::ReceivingTerminalDisconnected`].
    pub fn answer_viewer_requests_at_session_ending(&mut self) {
        let open_requests: Vec<WaitingOpenOnViewer> = self
            .waiting_viewer_requests
            .open_on_viewer_by_request_id
            .extract_if(.., |_, _| true)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in open_requests {
            let _ = waiting.response_sender.send(IpcResult::ViewerOpenResult(
                ViewerOpenOutcome::Refused {
                    failed_target: waiting.failed_target,
                    refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
                },
            ));
        }
        let clipboard_reads: Vec<WaitingClipboardRead> = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .extract_if(.., |_, _| true)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in clipboard_reads {
            self.settle_clipboard_read(
                waiting.response_sender.as_ref(),
                waiting.osc52_pane_id,
                &waiting.clipboard_targets,
                waiting.kept_clipboard_text.as_deref(),
                ClipboardReadOutcome::Refused {
                    refusal: ClipboardReadRefusal::ReceivingTerminalDisconnected,
                },
            );
        }
    }

    pub(crate) fn find_pane_link(
        &self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        line_index: u32,
        column_index: u32,
    ) -> PaneLink {
        if !can_pane_command_use_viewer(caller_origin) {
            return PaneLink::NoLink;
        }
        let Some(terminal_engine) = self.terminal_engine_by_pane_id.get(&pane_id) else {
            return PaneLink::NoLink;
        };
        let terminal_state = terminal_engine.get_terminal_state();
        let active_grid = terminal_state.get_active_grid();
        let Ok(row_index) = u16::try_from(line_index) else {
            return PaneLink::NoLink;
        };
        let Ok(column_index) = u16::try_from(column_index) else {
            return PaneLink::NoLink;
        };
        let Some(cell) = active_grid.get_cell(row_index, column_index) else {
            return PaneLink::NoLink;
        };
        let Some(hyperlink_id) = cell.get_style().get_hyperlink_id() else {
            return PaneLink::NoLink;
        };
        let rows = terminal_state.get_scrolled_view(0).0;
        let Some(hyperlink) = terminal_state
            .list_hyperlink_entries_for_rows(&rows)
            .into_iter()
            .find(|hyperlink| hyperlink.hyperlink_id == hyperlink_id)
        else {
            return PaneLink::NoLink;
        };
        let uri = hyperlink.uri.to_string();
        PaneLink::Uri { uri }
    }
}

#[cfg(test)]
mod tests;

/// Where a clipboard read sends its answer: to the requesting connection,
/// or as an `OSC 52` reply into the pane's output.
struct ClipboardReadReply {
    response_sender: Option<Sender<IpcResult>>,
    osc52_pane_id: Option<PaneId>,
}

/// Whether a clipboard read refusal from the receiving terminal gets the
/// session's kept clipboard text instead: no receiving terminal, a denied
/// prompt, a prompt that timed out, a receiving terminal that disconnected,
/// and a read the receiving terminal failed.
fn should_use_kept_clipboard_text(refusal: &ClipboardReadRefusal) -> bool {
    matches!(
        refusal,
        ClipboardReadRefusal::NoReceivingTerminal
            | ClipboardReadRefusal::Denied
            | ClipboardReadRefusal::TimedOut
            | ClipboardReadRefusal::ReceivingTerminalDisconnected
            | ClipboardReadRefusal::ReadFailed
    )
}

/// The next OSC 52 read reply for `pane_id` when `request_clipboard_read`
/// refuses the request before it reaches a receiving terminal.
fn refuse_immediate_clipboard_read(
    response_sender: Option<&Sender<IpcResult>>,
    osc52_pane_id: Option<PaneId>,
    clipboard_targets: &str,
    outcome: ClipboardReadOutcome,
) -> Option<Vec<u8>> {
    if let Some(response_sender) = response_sender {
        let reply_outcome = fit_clipboard_read_outcome_in_reply_frame(outcome.clone());
        let _ = response_sender.send(IpcResult::ClipboardRead(reply_outcome));
    }
    osc52_pane_id.map(|_| encode_osc52_read_reply(clipboard_targets, &outcome))
}

/// The outcome for one clipboard read reply frame. Text that does not fit in
/// one frame becomes a [`ClipboardReadRefusal::ReplyTooLarge`] refusal.
fn fit_clipboard_read_outcome_in_reply_frame(
    outcome: ClipboardReadOutcome,
) -> ClipboardReadOutcome {
    let ClipboardReadOutcome::Text { clipboard_text } = &outcome else {
        return outcome;
    };
    if compute_clipboard_read_reply_byte_count(clipboard_text) > MAX_FRAME_BYTE_COUNT as usize {
        return ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReplyTooLarge {
                maximum_reply_byte_count: MAX_FRAME_BYTE_COUNT as usize,
            },
        };
    }
    outcome
}

/// The JSON byte count of a clipboard read reply frame that carries
/// `clipboard_text`.
fn compute_clipboard_read_reply_byte_count(clipboard_text: &str) -> usize {
    struct ByteCounter(usize);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let empty_reply = IpcResponse {
        request_id: Some(u64::MAX),
        answer_result: IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: String::new(),
        }),
    };
    let mut empty_counter = ByteCounter(0);
    if serde_json::to_writer(&mut empty_counter, &empty_reply).is_err() {
        return usize::MAX;
    }
    let mut text_counter = ByteCounter(0);
    if serde_json::to_writer(&mut text_counter, clipboard_text).is_err() {
        return usize::MAX;
    }
    empty_counter
        .0
        .saturating_add(text_counter.0)
        .saturating_sub(2)
}

/// The OSC 52 reply bytes for `outcome`.
fn encode_osc52_read_reply(clipboard_targets: &str, outcome: &ClipboardReadOutcome) -> Vec<u8> {
    let (reply_targets, clipboard_text) = match outcome {
        ClipboardReadOutcome::Text { clipboard_text } => ("c", clipboard_text.as_str()),
        ClipboardReadOutcome::Refused { .. } => (
            clipboard_targets
                .chars()
                .next()
                .map(|first_target| &clipboard_targets[..first_target.len_utf8()])
                .unwrap_or("c"),
            "",
        ),
    };
    let mut reply_bytes = Vec::with_capacity(
        "\x1b]52;".len() + reply_targets.len() + 2 + clipboard_text.len().div_ceil(3) * 4,
    );
    reply_bytes.extend_from_slice(b"\x1b]52;");
    reply_bytes.extend_from_slice(reply_targets.as_bytes());
    reply_bytes.push(b';');
    reply_bytes.extend_from_slice(STANDARD.encode(clipboard_text.as_bytes()).as_bytes());
    reply_bytes.extend_from_slice(b"\x1b\\");
    reply_bytes
}
