//! Forward starts that a pane asks its receiving terminal to carry:
//! `koshi forward` in a pane asks the session, the session asks the
//! terminal whose keys last reached the pane, and the terminal answers
//! once the forward stands or a refusal names why it does not. The
//! pane command returns as soon as the answer lands.
//!
//! Every request gets exactly one answer:
//!
//! - the terminal started the forward: `ForwardStarted` with the
//!   record id, the bound listen end, and the terminal's label;
//! - the terminal refused it, or no terminal may receive it:
//!   `ForwardRefused` with the reason as a sentence;
//! - the terminal left the session and its saved view stopped
//!   standing, the session started to end first, or the session
//!   restarted before the terminal answered: a refusal that names the
//!   cause. While the terminal's link is dropped and its saved view
//!   stands, the start waits for its answer, as a pane download waits
//!   for its terminal to rebind.
//! - the request arrived after the session told its clients it
//!   restarts: the [`IpcErrorCode::Restarting`] refusal, and the
//!   forward did not start.
//!
//! An answer that arrives after its request was answered, or from a
//! client the request was not sent to, is dropped.

use super::*;

use std::collections::{btree_map, HashSet};
use std::sync::mpsc::Sender;
use std::time::SystemTime;

use koshi_core::client::ClientOrigin;
use koshi_ipc::forward_stream::{ForwardConnectEnd, ForwardDirection, ForwardListenEnd};
use koshi_ipc::protocol::{
    format_no_such_pane_message, ForwardStartOutcome, IpcErrorCode, IpcErrorPayload, IpcResult,
    ViewerConsent,
};

use crate::ipc_server::SESSION_RESTARTING_MESSAGE;
use crate::runtime::command::download_offer::PickRefusal;
use crate::runtime::event::SessionEnding;

/// The forward starts that wait for their terminal's answer, keyed by
/// the number each start carried. Numbers rise with every start, so
/// the first entry has the earliest answer deadline.
#[derive(Debug, Default)]
pub(crate) struct WaitingForwardStarts {
    /// The number the next start carries.
    next_forward_start_request_id: u64,
    /// Each start that waits, by its number.
    waiting_forward_start_by_request_id: BTreeMap<u64, WaitingForwardStart>,
}

/// One forward start that waits for its terminal's answer.
#[derive(Debug)]
struct WaitingForwardStart {
    /// The client the start was sent to.
    client_id: ClientId,
    /// The label of the receiving terminal, as the started answer
    /// names it.
    receiving_client_label: String,
    /// When the terminal's saved view stops standing, set when the
    /// terminal departed with a standing view. `None` while the
    /// terminal is attached: the start waits for its answer.
    return_deadline: Option<SystemTime>,
    /// Where the caller's answer goes.
    response_sender: Sender<IpcResult>,
}

impl WaitingForwardStart {
    /// Send the caller `answer`.
    fn send_answer(self, answer: IpcResult) {
        // A caller that stopped waiting dropped its receiver.
        let _ = self.response_sender.send(answer);
    }
}

/// Why a terminal cannot receive a pane-started forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardBlock {
    /// The terminal holds a one-session token.
    OneSessionToken,
    /// The terminal runs as another account on this machine.
    OtherAccount,
    /// The terminal's person has not allowed this server to act on
    /// their machine.
    RemoteActionsNotAllowed,
}

impl Server {
    /// Ask the receiving terminal of `pane_id` to start one forward.
    /// The answer for the caller goes into `response_sender`.
    pub(crate) fn start_forward_on_receiving_client(
        &mut self,
        pane_id: PaneId,
        receiving_client_id: Option<ClientId>,
        direction: ForwardDirection,
        listen_end: ForwardListenEnd,
        connect_end: ForwardConnectEnd,
        response_sender: Sender<IpcResult>,
    ) {
        let refuse = |message: String| {
            let _ = response_sender.send(IpcResult::ForwardRefused { message });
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
        if self.event_bus.get_ending_notice().get_session_ending() == Some(SessionEnding::Quit) {
            refuse("session is stopping".to_string());
            return;
        }
        if self.get_session_for_pane(pane_id).is_none() {
            refuse(format_no_such_pane_message(pane_id));
            return;
        }
        let (receiving_client_id, receiving_client_origin) = match self.pick_receiving_client(
            pane_id,
            receiving_client_id,
            |client_id, client_origin| self.find_forward_block(client_id, client_origin),
        ) {
            Ok(pick) => pick,
            Err(pick_refusal) => {
                refuse(self.format_forward_pick_refusal(pick_refusal));
                return;
            }
        };
        if receiving_client_origin == (ClientOrigin::Local { is_same_user: true }) {
            refuse(format!(
                "pane {pane_id} is already on this machine; its ports need no forward"
            ));
            return;
        }
        let Some(subscriber_id) = self.find_subscriber_id_by_client_id(receiving_client_id) else {
            refuse(format!(
                "client {receiving_client_id} is not reading the session; the forward did not start"
            ));
            return;
        };
        let forward_start_request_id = self.waiting_forward_starts.next_forward_start_request_id;
        self.waiting_forward_starts.next_forward_start_request_id += 1;
        if !self.event_bus.try_send_forward_start_request(
            subscriber_id,
            forward_start_request_id,
            direction,
            listen_end,
            connect_end,
        ) {
            refuse(format!(
                "client {receiving_client_id} is not reading the session; the forward did not start"
            ));
            return;
        }
        self.waiting_forward_starts
            .waiting_forward_start_by_request_id
            .insert(
                forward_start_request_id,
                WaitingForwardStart {
                    client_id: receiving_client_id,
                    receiving_client_label: self.format_client_label(receiving_client_id),
                    return_deadline: None,
                    response_sender,
                },
            );
    }

    /// The refusal sentence for a receiving-terminal pick that found
    /// no terminal.
    fn format_forward_pick_refusal(&self, pick_refusal: PickRefusal<ForwardBlock>) -> String {
        match pick_refusal {
            PickRefusal::NamedClientNotAttached { client_id } => {
                format!("client {client_id} is not attached to this session")
            }
            PickRefusal::NamedClientBlocked {
                client_id,
                block_reason,
            }
            | PickRefusal::LastTypistBlocked {
                client_id,
                block_reason,
            } => self.format_forward_block(client_id, block_reason),
            PickRefusal::SeveralClientsCanReceive { client_ids } => {
                let client_labels: Vec<String> = client_ids
                    .iter()
                    .map(|client_id| self.format_client_label(*client_id))
                    .collect();
                format!(
                    "several terminals can receive this forward: {}; name one with --client <id>",
                    client_labels.join(", ")
                )
            }
            PickRefusal::NoClientCanReceive => "no terminal can receive this forward".to_string(),
        }
    }

    /// The refusal sentence for one blocked terminal.
    fn format_forward_block(&self, client_id: ClientId, block: ForwardBlock) -> String {
        let client_label = self.format_client_label(client_id);
        match block {
            ForwardBlock::OneSessionToken => format!(
                "{client_label} holds a one-session token; a forward needs a whole-machine grant"
            ),
            ForwardBlock::OtherAccount => {
                format!("{client_label} runs as another account on this machine")
            }
            ForwardBlock::RemoteActionsNotAllowed => format!(
                "{client_label} does not allow this server to act on it; allow-remote-actions"
            ),
        }
    }

    /// Why the terminal `client_id` of origin `client_origin` cannot
    /// receive a pane-started forward, or `None` when it can. A client
    /// with no consent record reads as all-false consent.
    fn find_forward_block(
        &self,
        client_id: ClientId,
        client_origin: ClientOrigin,
    ) -> Option<ForwardBlock> {
        let viewer_consent = self
            .viewer_consent_by_client_id
            .get(&client_id)
            .copied()
            .unwrap_or(ViewerConsent {
                can_server_act_on_viewer: false,
                should_show_system_notifications: false,
            });
        match client_origin {
            ClientOrigin::Local {
                is_same_user: false,
            } => Some(ForwardBlock::OtherAccount),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            } => Some(ForwardBlock::OneSessionToken),
            ClientOrigin::Local { is_same_user: true } => None,
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            } => {
                if viewer_consent.can_server_act_on_viewer {
                    None
                } else {
                    Some(ForwardBlock::RemoteActionsNotAllowed)
                }
            }
        }
    }

    /// Answer the caller of the start numbered
    /// `forward_start_request_id` with `client_id`'s outcome. An
    /// answer to a start that does not wait, or from a client the
    /// start was not sent to, is dropped.
    pub(crate) fn answer_forward_start(
        &mut self,
        client_id: ClientId,
        forward_start_request_id: u64,
        outcome: ForwardStartOutcome,
    ) {
        let waiting_forward_start = match self
            .waiting_forward_starts
            .waiting_forward_start_by_request_id
            .entry(forward_start_request_id)
        {
            btree_map::Entry::Occupied(waiting_entry)
                if waiting_entry.get().client_id == client_id =>
            {
                waiting_entry.remove()
            }
            _ => {
                tracing::debug!(
                    %client_id,
                    forward_start_request_id,
                    "dropping an answer to a forward start that does not wait for this client"
                );
                return;
            }
        };
        let answer = match outcome {
            ForwardStartOutcome::Started {
                forward_id,
                bound_listen_end,
            } => IpcResult::ForwardStarted {
                forward_id,
                bound_listen_end,
                receiving_client_label: waiting_forward_start.receiving_client_label.clone(),
            },
            ForwardStartOutcome::Refused { message } => IpcResult::ForwardRefused { message },
        };
        waiting_forward_start.send_answer(answer);
    }

    /// Note that `client_id` departed. A start whose terminal's saved
    /// view stands keeps waiting until that view stops standing; one
    /// with no standing view is answered at once, as a pane download
    /// whose terminal left for good is withdrawn.
    pub(crate) fn note_forward_start_client_departed(
        &mut self,
        client_id: ClientId,
        observed_time: SystemTime,
    ) {
        match self
            .saved_view_store
            .find_view_expiry_by_client_id(client_id, observed_time)
        {
            Some(return_deadline) => {
                for waiting_forward_start in self
                    .waiting_forward_starts
                    .waiting_forward_start_by_request_id
                    .values_mut()
                {
                    if waiting_forward_start.client_id == client_id {
                        waiting_forward_start.return_deadline = Some(return_deadline);
                    }
                }
            }
            None => {
                let departed_forward_starts: Vec<WaitingForwardStart> = self
                    .waiting_forward_starts
                    .waiting_forward_start_by_request_id
                    .extract_if(.., |_, waiting_forward_start| {
                        waiting_forward_start.client_id == client_id
                    })
                    .map(|(_, waiting_forward_start)| waiting_forward_start)
                    .collect();
                for waiting_forward_start in departed_forward_starts {
                    let client_label = waiting_forward_start.receiving_client_label.clone();
                    waiting_forward_start.send_answer(IpcResult::ForwardRefused {
                        message: format!("{client_label} left the session"),
                    });
                }
            }
        }
    }

    /// Answer every start whose terminal's saved view stopped standing
    /// at or before `current_time`.
    pub(crate) fn answer_overdue_forward_starts(&mut self, current_time: SystemTime) {
        let overdue_forward_starts: Vec<WaitingForwardStart> = self
            .waiting_forward_starts
            .waiting_forward_start_by_request_id
            .extract_if(.., |_, waiting_forward_start| {
                waiting_forward_start
                    .return_deadline
                    .is_some_and(|return_deadline| return_deadline <= current_time)
            })
            .map(|(_, waiting_forward_start)| waiting_forward_start)
            .collect();
        for waiting_forward_start in overdue_forward_starts {
            let client_label = waiting_forward_start.receiving_client_label.clone();
            waiting_forward_start.send_answer(IpcResult::ForwardRefused {
                message: format!("{client_label} left the session"),
            });
        }
    }

    /// The earliest instant a waiting start's terminal stops standing
    /// to return, or `None` when no start waits on a departed terminal.
    pub(crate) fn find_earliest_forward_start_deadline(&self) -> Option<SystemTime> {
        self.waiting_forward_starts
            .waiting_forward_start_by_request_id
            .values()
            .filter_map(|waiting_forward_start| waiting_forward_start.return_deadline)
            .min()
    }

    /// Answer every waiting start, for a session that ends with
    /// `session_ending`.
    pub fn answer_forward_starts_at_session_ending(&mut self, session_ending: SessionEnding) {
        let ending_text = match session_ending {
            SessionEnding::Quit => "stop",
            SessionEnding::Restarting => "restart",
        };
        let waiting_forward_starts = std::mem::take(
            &mut self
                .waiting_forward_starts
                .waiting_forward_start_by_request_id,
        );
        for (_, waiting_forward_start) in waiting_forward_starts {
            let client_id = waiting_forward_start.client_id;
            waiting_forward_start.send_answer(IpcResult::ForwardRefused {
                message: format!(
                    "the session began to {ending_text} before client {client_id} answered; \
                     the forward starts if that client read the request"
                ),
            });
        }
    }

    /// The TCP ports the processes under `pane_id` listen on.
    pub(crate) fn list_pane_listening_ports(&self, pane_id: PaneId) -> IpcResult {
        if self.get_session_for_pane(pane_id).is_none() {
            return IpcResult::ForwardRefused {
                message: format_no_such_pane_message(pane_id),
            };
        }
        let pane_records = self.list_live_pane_records();
        let Some(pane_record) = pane_records
            .iter()
            .find(|pane_record| pane_record.pane_id == pane_id)
        else {
            return IpcResult::PaneListeningPorts { ports: Vec::new() };
        };
        let root_process_id = pane_record.process_id;
        let all_process_records =
            koshi_host::process_tree::list_process_records().unwrap_or_default();
        let Some(root_record) = all_process_records
            .iter()
            .find(|process_record| process_record.process_id == root_process_id)
        else {
            return IpcResult::PaneListeningPorts { ports: Vec::new() };
        };
        let member_records = koshi_host::process_tree::list_member_records(
            std::slice::from_ref(root_record),
            &all_process_records,
        );
        let mut process_ids: HashSet<u32> = HashSet::from([root_process_id]);
        for member_record in &member_records {
            process_ids.insert(member_record.process_id);
        }
        let ports: Vec<u16> =
            koshi_host::socket_table::list_listening_tcp_ports_of_processes(&process_ids)
                .into_iter()
                .map(|listening_port| listening_port.port)
                .collect();
        IpcResult::PaneListeningPorts { ports }
    }
}

#[cfg(test)]
mod tests;
