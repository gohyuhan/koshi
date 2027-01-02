//! Viewer open, clipboard read, and pane-link requests from pane commands.
//!
//! A pane command names a pane and, optionally, one receiving terminal. The
//! session checks that a receiving terminal may act, queues the request on that
//! terminal's event stream, and answers the caller when the terminal settles
//! or leaves. When the caller ends before the answer, the session withdraws
//! the request from the terminal.

use super::*;
use koshi_core::clipboard::ClipboardTargets;

use crate::runtime::event::{RuntimeEvent, SessionEnding, ViewerRequestCaller};
use std::collections::{btree_map, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use koshi_core::client::ClientOrigin;
use koshi_core::text::{find_drive_path_in_url_path, format_file_url, parse_file_url};
use koshi_ipc::event::ViewerRequest;
use koshi_ipc::file_service::{build_path_names, validate_path_names};
use koshi_ipc::protocol::{
    ClipboardReadOutcome, ClipboardReadRefusal, IpcErrorCode, IpcErrorPayload, IpcResponse,
    IpcResult, PaneLink, PaneLinkLocation, SessionPathKind, ViewerConsent, ViewerOpenOutcome,
    ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::transport::MAX_FRAME_BYTE_COUNT;
use koshi_terminal::selection::link_text::{FilePathText, LinkText};

use crate::ipc_server::SESSION_RESTARTING_MESSAGE;

/// The longest time a clipboard read waits for the receiving terminal's answer.
const REMOTE_CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(100);

/// The most file checks that run at once for one client.
const MAX_RUNNING_FILE_CHECK_COUNT: usize = 4;

#[derive(Debug, Default)]
pub(crate) struct WaitingViewerRequests {
    next_open_on_viewer_request_id: u64,
    open_on_viewer_by_request_id: BTreeMap<u64, WaitingOpenOnViewer>,
    next_clipboard_read_request_id: u64,
    clipboard_read_by_request_id: BTreeMap<u64, WaitingClipboardRead>,
    /// The number the next file check takes.
    next_file_check_number: u64,
    /// The file checks for each client's link lookups. A client with none has no
    /// entry.
    file_checks_by_client_id: BTreeMap<ClientId, ClientFileChecks>,
}

/// The file checks for one client's link lookups.
#[derive(Debug, Default)]
struct ClientFileChecks {
    /// The numbers of the checks that run, at most
    /// [`MAX_RUNNING_FILE_CHECK_COUNT`].
    running_file_check_numbers: BTreeSet<u64>,
    /// The newest lookup that waits until one of them ends.
    waiting_link_lookup: Option<WaitingLinkLookup>,
}

/// A link lookup whose file check has not started.
#[derive(Debug)]
struct WaitingLinkLookup {
    /// The `request_id` the answer carries.
    request_id: u64,
    possible_file_link: PossibleFileLink,
}

#[derive(Debug)]
struct WaitingOpenOnViewer {
    client_id: ClientId,
    failed_target: ViewerOpenTarget,
    caller: ViewerRequestCaller,
}

#[derive(Debug)]
struct WaitingClipboardRead {
    client_id: ClientId,
    reply: ClipboardReadReply,
    clipboard_targets: ClipboardTargets,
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

impl Server {
    pub(crate) fn open_on_viewer_on_receiving_client(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        targets: Vec<ViewerOpenTarget>,
        options: koshi_ipc::protocol::ViewerOpenOptions,
        caller: ViewerRequestCaller,
    ) {
        let Some(failed_target) = targets.first().cloned() else {
            let _ = caller
                .response_sender
                .send(IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::MalformedRequest,
                    message: "an OpenOnViewer request names at least one target".to_owned(),
                }));
            return;
        };
        let refuse = |failed_target: ViewerOpenTarget, refusal: ViewerOpenRefusal| {
            let _ = caller.response_sender.send(IpcResult::ViewerOpenResult(
                ViewerOpenOutcome::Refused {
                    failed_target,
                    refusal,
                },
            ));
        };
        if self.event_bus.get_ending_notice().get_session_ending()
            == Some(SessionEnding::Restarting)
        {
            let _ = caller
                .response_sender
                .send(IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::Restarting,
                    message: SESSION_RESTARTING_MESSAGE.to_owned(),
                }));
            return;
        }
        if self.get_session_for_pane(pane_id).is_none() {
            refuse(failed_target, ViewerOpenRefusal::NoReceivingTerminal);
            return;
        }
        if !caller_origin.has_session_account_access() {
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
                    caller,
                },
            );
    }

    /// Read the clipboard of the terminal that receives for `pane_id`, for
    /// `caller`. `is_read_stand_in` states whether the caller prints the kept
    /// clipboard text when that terminal refuses or cannot receive.
    pub(crate) fn read_clipboard_on_receiving_client(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        clipboard_targets: ClipboardTargets,
        is_read_stand_in: bool,
        caller: ViewerRequestCaller,
    ) {
        let kept_clipboard_text = if is_read_stand_in {
            self.find_kept_clipboard_text(pane_id)
        } else {
            None
        };
        let _ = self.request_clipboard_read(
            caller_origin,
            pane_id,
            receiving_client_id,
            ClipboardReadReply::Caller(caller),
            clipboard_targets,
            kept_clipboard_text,
        );
    }

    /// Read the clipboard of the terminal that receives for `pane_id`, for an
    /// OSC 52 read in the pane's output. A read refused at once gives the bytes
    /// of its answer, for the caller to write to the pane.
    pub(crate) fn read_clipboard_from_pane_output(
        &mut self,
        pane_id: PaneId,
        clipboard_targets: ClipboardTargets,
    ) -> Option<Vec<u8>> {
        self.request_clipboard_read(
            ClientOrigin::Local { is_same_user: true },
            pane_id,
            None,
            ClipboardReadReply::PaneOutput { pane_id },
            clipboard_targets,
            None,
        )
    }

    fn request_clipboard_read(
        &mut self,
        caller_origin: ClientOrigin,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        reply: ClipboardReadReply,
        clipboard_targets: ClipboardTargets,
        kept_clipboard_text: Option<String>,
    ) -> Option<Vec<u8>> {
        let refuse = |refusal: ClipboardReadRefusal| -> Option<Vec<u8>> {
            reply.send_outcome(
                &clipboard_targets,
                kept_clipboard_text.as_deref(),
                ClipboardReadOutcome::Refused { refusal },
            )
        };
        if self.event_bus.get_ending_notice().get_session_ending()
            == Some(SessionEnding::Restarting)
        {
            let ClipboardReadReply::Caller(caller) = &reply else {
                return refuse(ClipboardReadRefusal::TimedOut);
            };
            let _ = caller
                .response_sender
                .send(IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::Restarting,
                    message: SESSION_RESTARTING_MESSAGE.to_owned(),
                }));
            return None;
        }
        if self.get_session_for_pane(pane_id).is_none() {
            return refuse(ClipboardReadRefusal::NoReceivingTerminal);
        }
        if !caller_origin.has_session_account_access() {
            return refuse(ClipboardReadRefusal::MissingAccess);
        }
        if !clipboard_targets.as_str().is_empty() && clipboard_targets.as_str() != "c" {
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
                    reply,
                    clipboard_targets,
                    kept_clipboard_text,
                    deadline: Instant::now() + REMOTE_CLIPBOARD_READ_TIMEOUT,
                },
            );
        None
    }

    /// Answer the clipboard read `waiting` with `outcome`.
    fn settle_clipboard_read(
        &mut self,
        waiting: WaitingClipboardRead,
        outcome: ClipboardReadOutcome,
    ) {
        let reply_bytes = waiting.reply.send_outcome(
            &waiting.clipboard_targets,
            waiting.kept_clipboard_text.as_deref(),
            outcome,
        );
        if let (ClipboardReadReply::PaneOutput { pane_id }, Some(reply_bytes)) =
            (waiting.reply, reply_bytes)
        {
            self.write_osc52_read_reply_bytes(pane_id, &reply_bytes);
        }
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
    /// `current_time` with [`ClipboardReadRefusal::TimedOut`], and withdraw it
    /// from its client.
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
                self.send_viewer_request_withdrawal(
                    waiting.client_id,
                    ViewerRequest::ClipboardRead {
                        clipboard_read_request_id,
                    },
                );
                self.settle_clipboard_read(
                    waiting,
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
                can_server_write_clipboard: true,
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
            .caller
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
        self.settle_clipboard_read(waiting, outcome);
    }

    pub(crate) fn note_viewer_request_client_departed(&mut self, client_id: ClientId) {
        self.waiting_viewer_requests
            .file_checks_by_client_id
            .remove(&client_id);
        let departed_open_requests: Vec<WaitingOpenOnViewer> = self
            .waiting_viewer_requests
            .open_on_viewer_by_request_id
            .extract_if(.., |_, waiting| waiting.client_id == client_id)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in departed_open_requests {
            let _ = waiting
                .caller
                .response_sender
                .send(IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
                    failed_target: waiting.failed_target,
                    refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
                }));
        }
        let departed_clipboard_reads: Vec<WaitingClipboardRead> = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .extract_if(.., |_, waiting| waiting.client_id == client_id)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in departed_clipboard_reads {
            self.settle_clipboard_read(
                waiting,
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
            let _ = waiting
                .caller
                .response_sender
                .send(IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
                    failed_target: waiting.failed_target,
                    refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
                }));
        }
        let clipboard_reads: Vec<WaitingClipboardRead> = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .extract_if(.., |_, _| true)
            .map(|(_, waiting)| waiting)
            .collect();
        for waiting in clipboard_reads {
            self.settle_clipboard_read(
                waiting,
                ClipboardReadOutcome::Refused {
                    refusal: ClipboardReadRefusal::ReceivingTerminalDisconnected,
                },
            );
        }
    }

    /// Remove every request that the connection filed under
    /// `connection_number` made and that waits, and tell the client it was
    /// sent to.
    pub(crate) fn withdraw_viewer_requests_of_connection(&mut self, connection_number: u64) {
        let withdrawn_open_requests = self
            .waiting_viewer_requests
            .open_on_viewer_by_request_id
            .extract_if(.., |_, waiting| {
                waiting.caller.connection_number == connection_number
            })
            .map(|(open_on_viewer_request_id, waiting)| {
                (
                    waiting.client_id,
                    ViewerRequest::OpenOnViewer {
                        open_on_viewer_request_id,
                    },
                )
            });
        let withdrawn_clipboard_reads = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .extract_if(.., |_, waiting| match &waiting.reply {
                ClipboardReadReply::Caller(caller) => caller.connection_number == connection_number,
                ClipboardReadReply::PaneOutput { .. } => false,
            })
            .map(build_clipboard_read_withdrawal);
        let mut withdrawn_requests: Vec<(ClientId, ViewerRequest)> = withdrawn_open_requests
            .chain(withdrawn_clipboard_reads)
            .collect();
        withdrawn_requests.extend(self.remove_forward_start_of_connection(connection_number));
        for (client_id, viewer_request) in withdrawn_requests {
            self.send_viewer_request_withdrawal(client_id, viewer_request);
        }
    }

    /// Remove every clipboard read that the output of `pane_id` made and that
    /// waits, and tell the client it was sent to.
    pub(crate) fn withdraw_clipboard_reads_of_pane(&mut self, pane_id: PaneId) {
        let withdrawn_requests: Vec<(ClientId, ViewerRequest)> = self
            .waiting_viewer_requests
            .clipboard_read_by_request_id
            .extract_if(.., |_, waiting| match &waiting.reply {
                ClipboardReadReply::PaneOutput {
                    pane_id: reading_pane_id,
                } => *reading_pane_id == pane_id,
                ClipboardReadReply::Caller(_) => false,
            })
            .map(build_clipboard_read_withdrawal)
            .collect();
        for (client_id, viewer_request) in withdrawn_requests {
            self.send_viewer_request_withdrawal(client_id, viewer_request);
        }
    }

    /// Put the withdrawal of `viewer_request` on the event queue of
    /// `client_id`. A client with no live queue gets none.
    fn send_viewer_request_withdrawal(
        &mut self,
        client_id: ClientId,
        viewer_request: ViewerRequest,
    ) {
        if let Some(subscriber_id) = self.find_subscriber_id_by_client_id(client_id) {
            self.event_bus
                .send_viewer_request_withdrawal(subscriber_id, viewer_request);
        }
    }

    /// Every request of a pane command that waits for the answer of
    /// `client_id`, in [`ViewerRequest`] order.
    pub(crate) fn list_client_waiting_viewer_requests(
        &self,
        client_id: ClientId,
    ) -> Vec<ViewerRequest> {
        let waiting_viewer_requests = &self.waiting_viewer_requests;
        let open_requests = waiting_viewer_requests
            .open_on_viewer_by_request_id
            .iter()
            .filter(|(_, waiting)| waiting.client_id == client_id)
            .map(
                |(open_on_viewer_request_id, _)| ViewerRequest::OpenOnViewer {
                    open_on_viewer_request_id: *open_on_viewer_request_id,
                },
            );
        let clipboard_reads = waiting_viewer_requests
            .clipboard_read_by_request_id
            .iter()
            .filter(|(_, waiting)| waiting.client_id == client_id)
            .map(
                |(clipboard_read_request_id, _)| ViewerRequest::ClipboardRead {
                    clipboard_read_request_id: *clipboard_read_request_id,
                },
            );
        open_requests
            .chain(clipboard_reads)
            .chain(self.list_client_waiting_forward_starts(client_id))
            .collect()
    }

    /// Look for the link at the cell `line_index`/`column_index` of
    /// `pane_id` and send `client_id` one [`Delivery::PaneLinkFound`] that
    /// answers its request `request_id`. `line_index` is an absolute row.
    ///
    /// Text that may name a file is answered after a thread of its own looked
    /// for the file ([`start_file_check`](Self::start_file_check)), and this call
    /// returns before that.
    pub(crate) fn answer_find_pane_link(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        pane_id: PaneId,
        line_index: u64,
        column_index: u16,
    ) {
        match self.find_link_target(client_id, pane_id, line_index, column_index) {
            LinkTarget::Settled(pane_link) => {
                self.send_pane_link(client_id, request_id, pane_link);
            }
            LinkTarget::PossibleFile(possible_file_link) => {
                self.start_file_check(client_id, request_id, possible_file_link);
            }
        }
    }

    /// Send `pane_link`, what the file check `file_check_number` found, as
    /// the answer to request `request_id` of `client_id`, then start the check of
    /// the lookup that waits. A check that does not run for that client sends
    /// nothing: the client left since.
    pub(crate) fn answer_finished_file_check(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        file_check_number: u64,
        pane_link: PaneLink,
    ) {
        let file_checks_by_client_id = &mut self.waiting_viewer_requests.file_checks_by_client_id;
        let Some(client_file_checks) = file_checks_by_client_id.get_mut(&client_id) else {
            return;
        };
        if !client_file_checks
            .running_file_check_numbers
            .remove(&file_check_number)
        {
            return;
        }
        let waiting_link_lookup = client_file_checks.waiting_link_lookup.take();
        if client_file_checks.running_file_check_numbers.is_empty() {
            file_checks_by_client_id.remove(&client_id);
        }
        self.send_pane_link(client_id, request_id, pane_link);
        if let Some(WaitingLinkLookup {
            request_id,
            possible_file_link,
        }) = waiting_link_lookup
        {
            self.start_file_check(client_id, request_id, possible_file_link);
        }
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
    ///    covers it ([`TextView::find_link_text`]). An OSC 8 link wins over the
    ///    text it covers, and a URL wins over a path.
    /// 2. A `file://` URI with no host, `localhost`, a loopback address or this
    ///    machine's name may be a file. Every other URI is settled.
    /// 3. A relative path starts at the pane's working directory
    ///    ([`resolve_pane_working_directory`](Self::resolve_pane_working_directory)),
    ///    and `~/` at the home folder of the account that runs the session. A
    ///    path that starts with `a/` or `b/` also reads without it, from the
    ///    repository's top folder and then from the working directory, after
    ///    every printed reading. `/dev/null` names nothing.
    ///
    /// While the pane's last reported working directory is on another machine,
    /// as in a shell over ssh, a path names no file here, and a URI names one only
    /// with this machine's name.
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
            .is_some_and(|client| client.get_origin().has_session_account_access());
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
        let mut file_paths = match text_view.find_link_text(line_index, column_index, cfg!(windows))
        {
            Some(LinkText::Url(url)) => {
                return build_uri_link_target(&url, is_text_from_this_machine);
            }
            Some(LinkText::FilePaths(file_paths)) if is_text_from_this_machine => file_paths,
            Some(LinkText::FilePaths(_)) | None => return NO_LINK,
        };
        file_paths.retain(|file_path| file_path.path_text != "/dev/null");
        let Some(first_file_path) = file_paths.first() else {
            return NO_LINK;
        };
        let link_without_file = PaneLink::MissingPath {
            path_text: first_file_path.path_text.clone(),
        };
        let working_directory = self.resolve_pane_working_directory(session.session_id, pane_id);
        LinkTarget::PossibleFile(PossibleFileLink {
            possible_files: build_possible_files(&file_paths, working_directory.as_deref()),
            link_without_file,
        })
    }

    /// Start a thread that looks for the files of `possible_file_link` and
    /// reports with [`RuntimeEvent::PaneLinkFileCheckFinished`]: the first one
    /// that exists. When none exists, it reports the link without a file, and
    /// when the session folder cannot name the one that does,
    /// [`PaneLink::NoLink`].
    ///
    /// While [`MAX_RUNNING_FILE_CHECK_COUNT`] checks run for `client_id`, the
    /// lookup waits until one of them ends, in place of the one that waited
    /// before. That one is answered with [`PaneLink::NoLink`], and so is a
    /// lookup for which no thread can start.
    fn start_file_check(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        possible_file_link: PossibleFileLink,
    ) {
        let waiting_viewer_requests = &mut self.waiting_viewer_requests;
        let running_file_check_count = waiting_viewer_requests
            .file_checks_by_client_id
            .get(&client_id)
            .map_or(0, |client_file_checks| {
                client_file_checks.running_file_check_numbers.len()
            });
        if running_file_check_count == MAX_RUNNING_FILE_CHECK_COUNT {
            let replaced_link_lookup = waiting_viewer_requests
                .file_checks_by_client_id
                .entry(client_id)
                .or_default()
                .waiting_link_lookup
                .replace(WaitingLinkLookup {
                    request_id,
                    possible_file_link,
                });
            if let Some(replaced_link_lookup) = replaced_link_lookup {
                self.send_pane_link(client_id, replaced_link_lookup.request_id, PaneLink::NoLink);
            }
            return;
        }
        let PossibleFileLink {
            possible_files,
            link_without_file,
        } = possible_file_link;
        let Some(inbox_sender) = self.runtime_inbox_sender.clone() else {
            self.send_pane_link(client_id, request_id, PaneLink::NoLink);
            return;
        };
        let file_check_number = waiting_viewer_requests.next_file_check_number;
        waiting_viewer_requests.next_file_check_number += 1;
        let spawn_result = std::thread::Builder::new()
            .name("koshi-link-file".to_owned())
            .spawn(move || {
                let found_link = possible_files.iter().find_map(|possible_file| {
                    let (real_path, path_kind) = find_real_path(&possible_file.resolve_path()?)?;
                    Some(build_session_path_link(
                        possible_file,
                        &real_path,
                        path_kind,
                    ))
                });
                let pane_link = match found_link {
                    Some(session_path_link) => session_path_link.unwrap_or(PaneLink::NoLink),
                    None => link_without_file,
                };
                let _ = inbox_sender.send(RuntimeEvent::PaneLinkFileCheckFinished {
                    client_id,
                    request_id,
                    file_check_number,
                    pane_link,
                });
            });
        if let Err(spawn_error) = spawn_result {
            tracing::warn!(%spawn_error, "could not start a thread that looks for a linked file");
            self.send_pane_link(client_id, request_id, PaneLink::NoLink);
            return;
        }
        waiting_viewer_requests
            .file_checks_by_client_id
            .entry(client_id)
            .or_default()
            .running_file_check_numbers
            .insert(file_check_number);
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
#[derive(Debug)]
struct PossibleFileLink {
    /// The files it may name, the most likely first.
    possible_files: Vec<PossibleFile>,
    /// The answer when a check finds no file.
    link_without_file: PaneLink,
}

/// One file that text of a pane may name.
#[derive(Debug)]
struct PossibleFile {
    /// Where the file would be: an absolute path, or a path under the top
    /// folder of the repository of `repository_search_start`.
    file_path: PathBuf,
    /// The folder whose repository `file_path` starts at, or `None` for an
    /// absolute `file_path`.
    repository_search_start: Option<PathBuf>,
    /// The line and the column the text names with it.
    location: Option<PaneLinkLocation>,
    /// The path, the URL or the link URI that names the file.
    link_text: String,
}

impl PossibleFile {
    /// The absolute path of this file, or `None` when no folder from
    /// `repository_search_start` up holds `.git`. A start that
    /// [`is_readable_path`] refuses gives `None` before anything is read.
    fn resolve_path(&self) -> Option<PathBuf> {
        let Some(search_start) = &self.repository_search_start else {
            return Some(self.file_path.clone());
        };
        if !is_readable_path(search_start) {
            return None;
        }
        let repository_root = search_start
            .ancestors()
            .find(|folder| folder.join(".git").exists())?;
        Some(repository_root.join(&self.file_path))
    }
}

/// The files that `file_paths`, the readings of one click, may name for a pane
/// in `working_directory`: each printed reading, then each reading that starts
/// with `a/` or `b/` without it, from the repository's top folder and from
/// `working_directory`.
fn build_possible_files(
    file_paths: &[FilePathText],
    working_directory: Option<&Path>,
) -> Vec<PossibleFile> {
    let build_possible_file = |file_path: &FilePathText, path: PathBuf| PossibleFile {
        file_path: path,
        repository_search_start: None,
        location: file_path.line_number.map(|line_number| PaneLinkLocation {
            line_number,
            column_number: file_path.column_number,
        }),
        link_text: file_path.path_text.clone(),
    };
    let mut possible_files: Vec<PossibleFile> = file_paths
        .iter()
        .filter_map(|file_path| {
            let path = resolve_printed_path(file_path, working_directory)?;
            Some(build_possible_file(file_path, path))
        })
        .collect();
    let Some(working_directory) = working_directory else {
        return possible_files;
    };
    for file_path in file_paths {
        let Some(diff_path) = ["a/", "b/"]
            .iter()
            .find_map(|prefix| file_path.named_path.strip_prefix(prefix))
        else {
            continue;
        };
        if file_path.is_in_home_folder || diff_path.starts_with('/') {
            continue;
        }
        possible_files.push(PossibleFile {
            repository_search_start: Some(working_directory.to_path_buf()),
            ..build_possible_file(file_path, PathBuf::from(diff_path))
        });
        possible_files.push(build_possible_file(
            file_path,
            working_directory.join(diff_path),
        ));
    }
    possible_files
}

/// The target of the link `uri`: a possible file for a `file://` URI of this
/// machine, and the URI itself for every other one. A `file://` URI with this
/// machine's own hostname is of this machine. One with no host, `localhost` or a
/// loopback address is when `is_text_from_this_machine` is `true`.
fn build_uri_link_target(uri: &str, is_text_from_this_machine: bool) -> LinkTarget {
    let uri_link = PaneLink::Uri {
        uri: uri.to_owned(),
    };
    let Some((url_host, url_path)) = parse_file_url(uri) else {
        return LinkTarget::Settled(uri_link);
    };
    let is_on_this_machine = is_own_hostname(url_host)
        || (is_text_from_this_machine && (url_host.is_empty() || is_loopback_host(url_host)));
    if !is_on_this_machine {
        return LinkTarget::Settled(uri_link);
    }
    let file_path = match find_drive_path_in_url_path(&url_path) {
        Some(drive_path) if cfg!(windows) => PathBuf::from(drive_path),
        _ => PathBuf::from(url_path),
    };
    let link_without_file = PaneLink::MissingPath {
        path_text: file_path.display().to_string(),
    };
    LinkTarget::PossibleFile(PossibleFileLink {
        possible_files: vec![PossibleFile {
            file_path,
            repository_search_start: None,
            location: None,
            link_text: uri.to_owned(),
        }],
        link_without_file,
    })
}

/// The path `printed_path` names when a program in `working_directory` prints it.
/// `None` for a relative path with no `working_directory`, and for a path in the
/// home folder of this account when there is none.
///
/// Example: `~/my\ notes.md` gives `/home/user/my notes.md`.
fn resolve_printed_path(
    printed_path: &FilePathText,
    working_directory: Option<&Path>,
) -> Option<PathBuf> {
    let named_path = Path::new(&printed_path.named_path);
    if printed_path.is_in_home_folder {
        return Some(std::env::home_dir()?.join(named_path));
    }
    if named_path.is_absolute() {
        return Some(named_path.to_path_buf());
    }
    Some(working_directory?.join(named_path))
}

/// Whether `path` may be read: an absolute path whose names are UTF-8. On
/// Windows it also has a drive and breaks no name rule, which refuses
/// `\\server\share\a.txt` and a device name, such as `C:\x\NUL`.
fn is_readable_path(path: &Path) -> bool {
    path.is_absolute()
        && build_path_names(path).is_ok_and(|path_names| {
            !cfg!(windows) || validate_path_names(&path_names, true).is_ok()
        })
}

/// The file or folder that `path` leads to, with every link in it followed, and
/// what it is. `None` when it leads to neither, and for a path that
/// [`is_readable_path`] refuses, before anything is read.
fn find_real_path(path: &Path) -> Option<(PathBuf, SessionPathKind)> {
    if !is_readable_path(path) {
        return None;
    }
    let real_path = std::fs::canonicalize(path).ok()?;
    let metadata = std::fs::metadata(&real_path).ok()?;
    if metadata.is_dir() {
        return Some((real_path, SessionPathKind::Folder));
    }
    metadata
        .is_file()
        .then_some((real_path, SessionPathKind::File))
}

/// The link to `possible_file`, which leads to `real_path`, a `path_kind`.
/// `None` when the session folder cannot name that path, as with a `\` in one
/// of its names.
fn build_session_path_link(
    possible_file: &PossibleFile,
    real_path: &Path,
    path_kind: SessionPathKind,
) -> Option<PaneLink> {
    let path_names = build_path_names(real_path).ok()?;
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
        path_kind,
        location: possible_file.location,
        link_text: possible_file.link_text.clone(),
    })
}

#[cfg(test)]
mod tests;

/// Where a clipboard read sends its answer.
#[derive(Debug)]
enum ClipboardReadReply {
    /// To the pane command that made the read.
    Caller(ViewerRequestCaller),
    /// As an `OSC 52` reply to the program in the pane `pane_id`, whose output
    /// made the read.
    PaneOutput {
        /// The pane.
        pane_id: PaneId,
    },
}

impl ClipboardReadReply {
    /// Send `outcome` to the caller, or give the `OSC 52` reply bytes to write
    /// to the pane. A refusal that [`should_use_kept_clipboard_text`] names
    /// becomes `kept_clipboard_text`, when there is one.
    fn send_outcome(
        &self,
        clipboard_targets: &ClipboardTargets,
        kept_clipboard_text: Option<&str>,
        outcome: ClipboardReadOutcome,
    ) -> Option<Vec<u8>> {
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
        match self {
            ClipboardReadReply::Caller(caller) => {
                let reply_outcome = fit_clipboard_read_outcome_in_reply_frame(outcome);
                let _ = caller
                    .response_sender
                    .send(IpcResult::ClipboardRead(reply_outcome));
                None
            }
            ClipboardReadReply::PaneOutput { .. } => {
                Some(encode_osc52_read_reply(clipboard_targets, &outcome))
            }
        }
    }
}

/// The client that the clipboard read `waiting` was sent to, and the request to
/// withdraw there.
fn build_clipboard_read_withdrawal(
    (clipboard_read_request_id, waiting): (u64, WaitingClipboardRead),
) -> (ClientId, ViewerRequest) {
    (
        waiting.client_id,
        ViewerRequest::ClipboardRead {
            clipboard_read_request_id,
        },
    )
}

/// Whether a clipboard read refusal from the receiving terminal gets the
/// session's kept clipboard text instead: no receiving terminal, a denied
/// prompt, a prompt that timed out, a receiving terminal that disconnected, a
/// read the receiving terminal failed, and a receiving terminal that could not
/// ask.
fn should_use_kept_clipboard_text(refusal: &ClipboardReadRefusal) -> bool {
    matches!(
        refusal,
        ClipboardReadRefusal::NoReceivingTerminal
            | ClipboardReadRefusal::Denied
            | ClipboardReadRefusal::TimedOut
            | ClipboardReadRefusal::ReceivingTerminalDisconnected
            | ClipboardReadRefusal::ReadFailed
            | ClipboardReadRefusal::QuestionLimitReached
    )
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
fn encode_osc52_read_reply(
    clipboard_targets: &ClipboardTargets,
    outcome: &ClipboardReadOutcome,
) -> Vec<u8> {
    let clipboard_targets = clipboard_targets.as_str();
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
