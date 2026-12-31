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
//! - the terminal refused it: `ForwardRefused` with the terminal's label
//!   and its reason, such as `laptop did not start the forward:
//!   localhost:3000 is in use on that machine`;
//! - no terminal may receive it: `ForwardRefused` with the reason as a
//!   sentence;
//! - the terminal's link dropped or the terminal left the session, the
//!   session started to end, or the session restarted before the
//!   terminal answered: a refusal that names the cause and says the
//!   forward stands if the terminal read the request.
//! - the caller closed its connection before the terminal answered: no
//!   answer, and the terminal takes its question away;
//! - the request arrived after the session told its clients it
//!   restarts: the [`IpcErrorCode::Restarting`] refusal, and the
//!   forward did not start.
//!
//! An answer that arrives after its request was answered, or from a
//! client the request was not sent to, is dropped.

use super::*;

use std::collections::btree_map;

use koshi_core::client::ClientOrigin;
use koshi_ipc::event::ViewerRequest;
use koshi_ipc::forward_stream::{ForwardConnectEnd, ForwardDirection, ForwardListenEnd};
use koshi_ipc::protocol::{
    format_no_such_pane_message, ForwardStartOutcome, IpcErrorCode, IpcErrorPayload, IpcResult,
    ViewerConsent,
};

use crate::ipc_server::SESSION_RESTARTING_MESSAGE;
use crate::runtime::event::{SessionEnding, ViewerRequestCaller};

/// The forward starts that wait for their terminal's answer, keyed by
/// the number each start carried.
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
    /// The pane command that waits for the answer.
    caller: ViewerRequestCaller,
}

impl WaitingForwardStart {
    /// Send the caller `answer`.
    fn send_answer(self, answer: IpcResult) {
        // A caller that stopped waiting dropped its receiver.
        let _ = self.caller.response_sender.send(answer);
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
    /// The receiving terminal is the last typist of the pane
    /// (`last_typist_client_id_by_pane_id`); a pane no attached
    /// terminal typed in refuses. The answer goes to `caller`.
    pub(crate) fn start_forward_on_receiving_client(
        &mut self,
        pane_id: PaneId,
        direction: ForwardDirection,
        listen_end: ForwardListenEnd,
        connect_end: ForwardConnectEnd,
        caller: ViewerRequestCaller,
    ) {
        let refuse = |message: String| {
            let _ = caller
                .response_sender
                .send(IpcResult::ForwardRefused { message });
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
        if self.event_bus.get_ending_notice().get_session_ending() == Some(SessionEnding::Quit) {
            refuse("session is stopping".to_string());
            return;
        }
        if self.get_session_for_pane(pane_id).is_none() {
            refuse(format_no_such_pane_message(pane_id));
            return;
        }
        let Some(receiving_client_id) =
            self.last_typist_client_id_by_pane_id.get(&pane_id).copied()
        else {
            refuse(format!(
                "No attached terminal typed in pane {pane_id}. A forward goes to the terminal that typed there."
            ));
            return;
        };
        let Some(receiving_client_origin) = self
            .get_session_for_pane(pane_id)
            .and_then(|session| session.clients.get_client_by_id(receiving_client_id))
            .map(|receiving_client| receiving_client.get_origin())
        else {
            refuse(format!(
                "client {receiving_client_id} is not attached to this session"
            ));
            return;
        };
        if let Some(forward_block) =
            self.find_forward_block(receiving_client_id, receiving_client_origin)
        {
            refuse(self.format_forward_block(receiving_client_id, forward_block));
            return;
        }
        if receiving_client_origin == (ClientOrigin::Local { is_same_user: true }) {
            refuse(format!(
                "Pane {pane_id} is already on this machine. Its ports need no forward."
            ));
            return;
        }
        let Some(subscriber_id) = self.find_subscriber_id_by_client_id(receiving_client_id) else {
            refuse(format!(
                "Client {receiving_client_id} is not reading the session. The forward did not start."
            ));
            return;
        };
        let forward_start_request_id = self.waiting_forward_starts.next_forward_start_request_id;
        self.waiting_forward_starts.next_forward_start_request_id += 1;
        if !self.event_bus.try_send_forward_start_request(
            subscriber_id,
            forward_start_request_id,
            pane_id,
            direction,
            listen_end,
            connect_end,
        ) {
            refuse(format!(
                "Client {receiving_client_id} is not reading the session. The forward did not start."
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
                    caller,
                },
            );
    }

    /// The refusal sentence for one blocked terminal.
    fn format_forward_block(&self, client_id: ClientId, block: ForwardBlock) -> String {
        let client_label = self.format_client_label(client_id);
        match block {
            ForwardBlock::OneSessionToken => format!(
                "{client_label} holds a one-session token. A forward needs a whole-machine grant."
            ),
            ForwardBlock::OtherAccount => {
                format!("{client_label} runs as another account on this machine")
            }
            ForwardBlock::RemoteActionsNotAllowed => format!(
                "{client_label} does not allow this server to act on it. To allow it, set `allow-remote-actions` for this server in koshi.kdl on the machine of that terminal."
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
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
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
            ForwardStartOutcome::Refused { message } => IpcResult::ForwardRefused {
                message: format!(
                    "{} did not start the forward: {message}",
                    waiting_forward_start.receiving_client_label
                ),
            },
        };
        waiting_forward_start.send_answer(answer);
    }

    /// Note that `client_id` departed: its link dropped or it left the
    /// session. Every start sent to it is answered at once with a
    /// refusal that names the terminal: a start request the terminal
    /// read before its link dropped is not sent again, and its answer
    /// does not reach this session.
    pub(crate) fn note_forward_start_client_departed(&mut self, client_id: ClientId) {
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
                message: format!(
                    "{client_label} left before it answered. The forward stands if that terminal read the request, and `koshi forward list` shows it."
                ),
            });
        }
    }

    /// Remove the start that the connection filed under `connection_number`
    /// made, and give the client it was sent to with its request. `None` when
    /// no start of that connection waits.
    pub(crate) fn remove_forward_start_of_connection(
        &mut self,
        connection_number: u64,
    ) -> Option<(ClientId, ViewerRequest)> {
        self.waiting_forward_starts
            .waiting_forward_start_by_request_id
            .extract_if(.., |_, waiting_forward_start| {
                waiting_forward_start.caller.connection_number == connection_number
            })
            .map(|(forward_start_request_id, waiting_forward_start)| {
                (
                    waiting_forward_start.client_id,
                    ViewerRequest::ForwardStart {
                        forward_start_request_id,
                    },
                )
            })
            .next()
    }

    /// Every start that waits for the answer of `client_id`, in number order.
    pub(crate) fn list_client_waiting_forward_starts(
        &self,
        client_id: ClientId,
    ) -> Vec<ViewerRequest> {
        self.waiting_forward_starts
            .waiting_forward_start_by_request_id
            .iter()
            .filter(|(_, waiting_forward_start)| waiting_forward_start.client_id == client_id)
            .map(
                |(forward_start_request_id, _)| ViewerRequest::ForwardStart {
                    forward_start_request_id: *forward_start_request_id,
                },
            )
            .collect()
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
            let client_label = waiting_forward_start.receiving_client_label.clone();
            waiting_forward_start.send_answer(IpcResult::ForwardRefused {
                message: format!(
                    "The session began to {ending_text} before {client_label} answered. The forward stands if that terminal read the request, and `koshi forward list` shows it."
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
        let all_process_records = match koshi_host::process_tree::list_process_records() {
            Ok(all_process_records) => all_process_records,
            Err(read_error) => {
                return IpcResult::ForwardRefused {
                    message: format!(
                        "The ports of pane {pane_id} are unknown. The process table of this machine did not read ({read_error})."
                    ),
                };
            }
        };
        let process_ids = crate::runtime::command::port_detection::list_member_process_ids_of_pane(
            root_process_id,
            &koshi_host::process_tree::ProcessTreeIndex::build(&all_process_records),
        );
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
