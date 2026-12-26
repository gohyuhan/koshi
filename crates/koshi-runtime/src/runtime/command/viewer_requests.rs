//! Viewer open, clipboard read, and pane-link requests from pane commands.
//!
//! A pane command names a pane and, optionally, one receiving terminal. The
//! session checks that a receiving terminal may act, queues the request on that
//! terminal's event stream, and answers the caller when the terminal settles
//! or leaves.

use super::*;

use crate::runtime::event::{RuntimeEvent, SessionEnding};
use std::collections::btree_map;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use koshi_core::client::ClientOrigin;
use koshi_core::text::{find_drive_path_in_url_path, format_file_url, parse_file_url};
use koshi_ipc::file_service::{build_path_names, validate_path_names};
use koshi_ipc::protocol::{
    ClipboardReadOutcome, ClipboardReadRefusal, IpcErrorCode, IpcErrorPayload, IpcResponse,
    IpcResult, PaneLink, PaneLinkLocation, ViewerConsent, ViewerOpenOutcome, ViewerOpenRefusal,
    ViewerOpenTarget,
};
use koshi_ipc::transport::MAX_FRAME_BYTE_COUNT;
use koshi_terminal::selection::link_text::LinkText;

use crate::ipc_server::SESSION_RESTARTING_MESSAGE;

/// The longest time a clipboard read waits for the receiving terminal's answer.
const REMOTE_CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(100);

#[derive(Debug, Default)]
pub(crate) struct WaitingViewerRequests {
    next_open_on_viewer_request_id: u64,
    open_on_viewer_by_request_id: BTreeMap<u64, WaitingOpenOnViewer>,
    next_clipboard_read_request_id: u64,
    clipboard_read_by_request_id: BTreeMap<u64, WaitingClipboardRead>,
    /// The number the next file check takes.
    next_file_check_number: u64,
    /// The file check that runs for a client's link lookup, by its number.
    running_file_check_number_by_client_id: BTreeMap<ClientId, u64>,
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

/// Whether a caller or a client at `caller_origin` has the access of the
/// account that runs the session: it is that account on this machine, or it
/// holds a whole-machine grant.
fn has_session_account_access(caller_origin: ClientOrigin) -> bool {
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
        if !has_session_account_access(caller_origin) {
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
        if !has_session_account_access(caller_origin) {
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
        self.waiting_viewer_requests
            .running_file_check_number_by_client_id
            .remove(&client_id);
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

    /// Look for the link at the cell `line_index`/`column_index` of
    /// `pane_id` and send `client_id` one [`Delivery::PaneLinkFound`] that
    /// answers its request `request_id`. `line_index` is an absolute row.
    ///
    /// Text that may name a file is answered after a thread of its own looked
    /// for the file, and this call returns before that. While such a look for
    /// `client_id` still runs, a text that may name a file is answered as one
    /// that names no file.
    pub(crate) fn answer_find_pane_link(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        pane_id: PaneId,
        line_index: u64,
        column_index: u16,
    ) {
        let pane_link = match self.find_link_target(client_id, pane_id, line_index, column_index) {
            LinkTarget::Settled(pane_link) => pane_link,
            LinkTarget::PossibleFile(possible_file_link) => {
                match self.start_file_check(client_id, request_id, possible_file_link) {
                    Ok(()) => return,
                    Err(link_without_file) => link_without_file,
                }
            }
        };
        self.send_pane_link(client_id, request_id, pane_link);
    }

    /// Send `pane_link`, what the file check `file_check_number` found, as
    /// the answer to request `request_id` of `client_id`. A check that is not
    /// the one running for that client sends nothing: the client left since.
    pub(crate) fn answer_finished_file_check(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        file_check_number: u64,
        pane_link: PaneLink,
    ) {
        let running_file_checks = &mut self
            .waiting_viewer_requests
            .running_file_check_number_by_client_id;
        if running_file_checks.get(&client_id) != Some(&file_check_number) {
            return;
        }
        running_file_checks.remove(&client_id);
        self.send_pane_link(client_id, request_id, pane_link);
    }

    /// Put the answer to `client_id`'s link lookup `request_id` on its event
    /// queue. A client with no live queue gets none.
    fn send_pane_link(&mut self, client_id: ClientId, request_id: u64, pane_link: PaneLink) {
        if let Some(subscriber_id) = self.find_subscriber_id_by_client_id(client_id) {
            self.event_bus
                .try_send_pane_link(subscriber_id, request_id, pane_link);
        }
    }

    /// What the cell `line_index`/`column_index` of `pane_id` names for
    /// `client_id`, before any file is looked for:
    ///
    /// 1. The OSC 8 link of the cell, else the plain URL or file path that
    ///    covers it ([`TextView::find_link_text`]).
    /// 2. A `file://` URI with no host, `localhost` or this machine's name may
    ///    be a file. Every other URI is settled.
    /// 3. A relative path starts at the pane's working directory
    ///    ([`resolve_pane_working_directory`](Self::resolve_pane_working_directory)),
    ///    and `~/` at the home folder of the account that runs the session.
    ///
    /// While the pane's last reported working directory is on another machine,
    /// as in a shell over ssh, a path and a URI with no host name no file here.
    ///
    /// [`PaneLink::NoLink`] for a client that is neither this user on this
    /// machine nor a holder of a whole-machine grant, for a pane of another
    /// session, and for a line or a pane that is gone.
    ///
    /// [`TextView::find_link_text`]: koshi_terminal::selection::TextView::find_link_text
    fn find_link_target(
        &self,
        client_id: ClientId,
        pane_id: PaneId,
        line_index: u64,
        column_index: u16,
    ) -> LinkTarget {
        const NO_LINK: LinkTarget = LinkTarget::Settled(PaneLink::NoLink);
        let Some(session) = self.get_session_for_client(client_id) else {
            return NO_LINK;
        };
        let has_access = session
            .clients
            .get_client_by_id(client_id)
            .is_some_and(|client| has_session_account_access(client.get_origin()));
        if !has_access || session.panes.get_pane_record_by_id(pane_id).is_none() {
            return NO_LINK;
        }
        let Some(terminal_engine) = self.terminal_engine_by_pane_id.get(&pane_id) else {
            return NO_LINK;
        };
        let terminal_state = terminal_engine.get_terminal_state();
        let text_view = terminal_state.get_text_view();
        let Some(cell) = text_view.get_cell(line_index, column_index) else {
            return NO_LINK;
        };
        let is_text_from_this_machine = terminal_state
            .get_current_working_directory()
            .is_none_or(|reported_directory| is_local_host(reported_directory.get_host()));
        if let Some(hyperlink_id) = cell.get_style().get_hyperlink_id() {
            return match terminal_state.find_hyperlink_uri(hyperlink_id) {
                Some(uri) => build_uri_link_target(uri, is_text_from_this_machine),
                None => NO_LINK,
            };
        }
        let file_paths = match text_view.find_link_text(line_index, column_index, cfg!(windows)) {
            Some(LinkText::Url(url)) => {
                return build_uri_link_target(&url, is_text_from_this_machine);
            }
            Some(LinkText::FilePaths(file_paths)) if is_text_from_this_machine => file_paths,
            Some(LinkText::FilePaths(_)) | None => return NO_LINK,
        };
        let working_directory = self.resolve_pane_working_directory(session.session_id, pane_id);
        let possible_files = file_paths
            .iter()
            .filter_map(|file_path| {
                Some(PossibleFile {
                    file_path: resolve_printed_path(
                        &file_path.path_text,
                        working_directory.as_deref(),
                    )?,
                    location: file_path.line_number.map(|line_number| PaneLinkLocation {
                        line_number,
                        column_number: file_path.column_number,
                    }),
                    link_text: file_path.path_text.clone(),
                })
            })
            .collect();
        LinkTarget::PossibleFile(PossibleFileLink {
            possible_files,
            link_without_file: PaneLink::NoLink,
        })
    }

    /// Start a thread that looks for the files of `possible_file_link` and
    /// reports with [`RuntimeEvent::PaneLinkFileCheckFinished`]: the first one
    /// that exists, else the link without a file.
    ///
    /// # Errors
    /// The link without a file, while a check for `client_id` still runs, and
    /// when no thread can start.
    fn start_file_check(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        possible_file_link: PossibleFileLink,
    ) -> Result<(), PaneLink> {
        let PossibleFileLink {
            possible_files,
            link_without_file,
        } = possible_file_link;
        let waiting_viewer_requests = &mut self.waiting_viewer_requests;
        let running_file_checks =
            &mut waiting_viewer_requests.running_file_check_number_by_client_id;
        let Some(inbox_sender) = self.runtime_inbox_sender.clone() else {
            return Err(link_without_file);
        };
        if running_file_checks.contains_key(&client_id) {
            return Err(link_without_file);
        }
        let file_check_number = waiting_viewer_requests.next_file_check_number;
        waiting_viewer_requests.next_file_check_number += 1;
        let link_after_check = link_without_file.clone();
        let spawn_result = std::thread::Builder::new()
            .name("koshi-link-file".to_owned())
            .spawn(move || {
                let pane_link = possible_files
                    .iter()
                    .find_map(find_session_file)
                    .unwrap_or(link_after_check);
                let _ = inbox_sender.send(RuntimeEvent::PaneLinkFileCheckFinished {
                    client_id,
                    request_id,
                    file_check_number,
                    pane_link,
                });
            });
        if let Err(spawn_error) = spawn_result {
            tracing::warn!(%spawn_error, "could not start a thread that looks for a linked file");
            return Err(link_without_file);
        }
        running_file_checks.insert(client_id, file_check_number);
        Ok(())
    }
}

/// What the cell of a link lookup names, before any file is looked for.
enum LinkTarget {
    /// The answer, with no file to look for.
    Settled(PaneLink),
    /// Text that may name a file of this machine.
    PossibleFile(PossibleFileLink),
}

/// Text of a pane that may name a file of this machine.
struct PossibleFileLink {
    /// The files it may name, the most likely first.
    possible_files: Vec<PossibleFile>,
    /// The answer when none of them exists.
    link_without_file: PaneLink,
}

/// One file that text of a pane may name.
struct PossibleFile {
    /// Where the file would be.
    file_path: PathBuf,
    /// The line and the column the text names with it.
    location: Option<PaneLinkLocation>,
    /// The path, the URL or the link URI that names the file.
    link_text: String,
}

/// The target of the link `uri`: a possible file for a `file://` URI of this
/// machine, and the URI itself for every other one. A `file://` URI with no
/// host is of this machine when `is_text_from_this_machine` is `true`.
fn build_uri_link_target(uri: &str, is_text_from_this_machine: bool) -> LinkTarget {
    let uri_link = PaneLink::Uri {
        uri: uri.to_owned(),
    };
    let Some((url_host, url_path)) = parse_file_url(uri) else {
        return LinkTarget::Settled(uri_link);
    };
    let is_on_this_machine = if url_host.is_empty() {
        is_text_from_this_machine
    } else {
        is_local_host(Some(url_host))
    };
    if !is_on_this_machine {
        return LinkTarget::Settled(uri_link);
    }
    let file_path = match find_drive_path_in_url_path(&url_path) {
        Some(drive_path) if cfg!(windows) => PathBuf::from(drive_path),
        _ => PathBuf::from(url_path),
    };
    LinkTarget::PossibleFile(PossibleFileLink {
        possible_files: vec![PossibleFile {
            file_path,
            location: None,
            link_text: uri.to_owned(),
        }],
        link_without_file: uri_link,
    })
}

/// The path `path_text` names when a program in `working_directory` prints it.
/// `~/` stands for the home folder of this account. Off Windows, a `\` before a
/// blank says that the path has shell escapes: each `\` goes, and the character
/// after it stays. `None` for a relative path with no `working_directory`, and
/// for `~/` with no home folder.
///
/// Example: `/work/my\ notes\(1\).md` gives `/work/my notes(1).md`.
fn resolve_printed_path(path_text: &str, working_directory: Option<&Path>) -> Option<PathBuf> {
    let has_shell_escapes = !cfg!(windows) && path_text.contains("\\ ");
    let path_text = if has_shell_escapes {
        remove_shell_escapes(path_text)
    } else {
        path_text.to_owned()
    };
    if let Some(path_in_home) = path_text.strip_prefix("~/") {
        return Some(std::env::home_dir()?.join(path_in_home));
    }
    let printed_path = Path::new(&path_text);
    if printed_path.is_absolute() {
        return Some(printed_path.to_path_buf());
    }
    Some(working_directory?.join(printed_path))
}

/// `escaped_text` with each `\` removed and the character after it kept.
fn remove_shell_escapes(escaped_text: &str) -> String {
    let mut plain_text = String::with_capacity(escaped_text.len());
    let mut characters = escaped_text.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            plain_text.extend(characters.next());
        } else {
            plain_text.push(character);
        }
    }
    plain_text
}

/// The link to `possible_file`, or `None` when it is no existing regular file.
/// Links in the path are followed, and the answer names the file they lead to.
///
/// A relative path, a path that is not valid UTF-8, and a Windows path with no
/// drive, such as `\\server\share\a.txt`, give `None` before anything is read.
fn find_session_file(possible_file: &PossibleFile) -> Option<PaneLink> {
    if !possible_file.file_path.is_absolute() {
        return None;
    }
    build_path_names(&possible_file.file_path).ok()?;
    let real_path = std::fs::canonicalize(&possible_file.file_path).ok()?;
    if !std::fs::metadata(&real_path).ok()?.is_file() {
        return None;
    }
    let path_names = build_path_names(&real_path).ok()?;
    validate_path_names(&path_names, cfg!(windows)).ok()?;
    let mut url_path = String::new();
    for (name_index, path_name) in path_names.iter().enumerate() {
        url_path.push('/');
        url_path.push_str(path_name);
        if cfg!(windows) && name_index == 0 {
            url_path.push(':');
        }
    }
    let host_name = koshi_pty::working_directory::get_local_hostname().unwrap_or_default();
    Some(PaneLink::SessionPath {
        file_uri: format_file_url(&host_name, &url_path),
        path_names,
        location: possible_file.location,
        link_text: possible_file.link_text.clone(),
    })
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
