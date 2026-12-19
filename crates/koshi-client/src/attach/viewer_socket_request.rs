//! Viewer socket requests a session sends this terminal
//! (`SessionEvent::ViewerSocketRequested`): the socket choice, the question
//! the person answers, and the relay to this terminal's local socket.
//!
//! 1. A request is refused while this terminal does not allow the server to
//!    act on it, or the terminal is not remote.
//! 2. The request uses this terminal's own socket without asking when the
//!    server's `share-sockets` lists the variable or `koshi forward ssh-agent`
//!    runs for the server.
//! 3. Otherwise the terminal asks `Allow once`, `Always for desk` or `Deny`.
//!    `Always` adds the variable to `share-sockets` of the server and allows
//!    the request.
//! 4. A local socket is opened before the allow answer leaves. A missing,
//!    failed or unreadable local socket answers refuse.
//! 5. Bytes cross between the request's session socket and the local socket
//!    in both directions. An end from either side ends the stream.
//!
//! A request that waits belongs to the connection it arrived on and removes
//! its question after 30 seconds.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::ids::PaneId;
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::IpcRequestKind;
use koshi_ipc::transport::{Connection, ConnectionCloser};
use koshi_ipc::viewer_socket_stream::{ViewerSocketFrame, MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT};

use super::{Home, Incoming, Uplink};
use crate::{Client, ViewerSocketAnswer};

/// The time a viewer socket question waits for an answer.
const VIEWER_SOCKET_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The most byte chunks the local socket writer queues for one stream.
const VIEWER_SOCKET_QUEUE_CHUNK_COUNT: usize = 16;

/// The viewer socket requests of one attachment.
pub(super) struct ViewerSocketRequests {
    /// The viewer's config folder, for an `Always` answer.
    config_directory: Option<PathBuf>,
    /// The local koshi runtime directory, for `koshi forward ssh-agent` markers.
    runtime_directory: Option<PathBuf>,
    /// The attach loop's incoming channel, for local socket reader threads.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// The connection whose requests this manager tracks.
    connection_index: Option<u64>,
    /// Whether the session may currently act on this terminal.
    can_server_act_on_viewer: bool,
    /// Requests waiting for the person's answer.
    waiting_by_request_id: BTreeMap<u64, WaitingViewerSocket>,
    /// Requests whose local socket connection is opening.
    pending_connect_by_request_id: BTreeMap<u64, PendingViewerSocketConnect>,
    /// Requests with a live local socket connection.
    active_by_request_id: BTreeMap<u64, ActiveViewerSocket>,
}

/// One viewer socket request whose local socket is opening.
struct PendingViewerSocketConnect {
    /// The connection the request arrived on.
    connection_index: u64,
}

/// One viewer socket request waiting for the person's answer.
struct WaitingViewerSocket {
    /// The connection the request arrived on.
    connection_index: u64,
    /// The socket variable the request shares.
    variable_name: String,
    /// The server name the question names and `Always` writes.
    server_reference: String,
    /// The instant the question removes itself.
    question_deadline: Instant,
}

/// One viewer socket stream with a live local socket.
struct ActiveViewerSocket {
    /// The connection the request arrived on.
    connection_index: u64,
    /// The local socket writer thread's queue.
    writer_sender: mpsc::SyncSender<Vec<u8>>,
    /// Closes the local socket connection when the stream ends.
    connection_closer: Arc<ConnectionCloser>,
}

impl ViewerSocketRequests {
    /// Create the empty viewer socket request manager for one attachment.
    pub(super) fn new(
        config_directory: Option<PathBuf>,
        runtime_directory: Option<PathBuf>,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Self {
        ViewerSocketRequests {
            config_directory,
            runtime_directory,
            incoming_sender,
            connection_index: None,
            can_server_act_on_viewer: false,
            waiting_by_request_id: BTreeMap::new(),
            pending_connect_by_request_id: BTreeMap::new(),
            active_by_request_id: BTreeMap::new(),
        }
    }

    /// Record the session's permission to act on this terminal for
    /// `connection_index`. A changed connection drops every waiting,
    /// pending and active request and sends nothing on the new connection.
    /// A revoked permission refuses waiters, ends active streams, and
    /// removes every question.
    pub(super) fn update_viewer_access(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        connection_index: u64,
        can_server_act_on_viewer: bool,
    ) {
        let did_connection_change = self.connection_index != Some(connection_index);
        let did_permission_revoke = self.can_server_act_on_viewer && !can_server_act_on_viewer;
        let did_access_change =
            did_connection_change || self.can_server_act_on_viewer != can_server_act_on_viewer;
        if did_access_change {
            self.connection_index = Some(connection_index);
            self.can_server_act_on_viewer = can_server_act_on_viewer;
        }
        if !did_connection_change && !did_permission_revoke {
            return;
        }
        let should_answer_old_connection = !did_connection_change;
        for (viewer_socket_request_id, _) in std::mem::take(&mut self.waiting_by_request_id) {
            client.remove_viewer_socket_request_notification(viewer_socket_request_id);
            if should_answer_old_connection {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            }
        }
        for (viewer_socket_request_id, _) in std::mem::take(&mut self.pending_connect_by_request_id)
        {
            if should_answer_old_connection {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            }
        }
        for (viewer_socket_request_id, active) in std::mem::take(&mut self.active_by_request_id) {
            active.connection_closer.close();
            drop(active.writer_sender);
            if should_answer_old_connection {
                uplink.send_viewer_socket_frame(ViewerSocketFrame::End {
                    viewer_socket_request_id,
                });
            }
        }
    }

    /// Refuse every request that waits and end every local socket stream.
    pub(super) fn reset_viewer_sockets(&mut self, uplink: &mut Uplink, client: &mut Client) {
        for (viewer_socket_request_id, _) in std::mem::take(&mut self.waiting_by_request_id) {
            client.remove_viewer_socket_request_notification(viewer_socket_request_id);
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
        }
        for (viewer_socket_request_id, _) in std::mem::take(&mut self.pending_connect_by_request_id)
        {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
        }
        for (viewer_socket_request_id, active) in std::mem::take(&mut self.active_by_request_id) {
            active.connection_closer.close();
            drop(active.writer_sender);
            uplink.send_viewer_socket_frame(ViewerSocketFrame::End {
                viewer_socket_request_id,
            });
        }
    }

    /// Take the request `viewer_socket_request_id` for `variable_name` from
    /// `pane_id`, which arrived on `connection_index` of the attachment to
    /// `home`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_viewer_socket_request(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        home: &Home,
        connection_index: u64,
        viewer_socket_request_id: u64,
        pane_id: PaneId,
        variable_name: String,
    ) {
        if !koshi_config::types::is_viewer_socket_variable_name(&variable_name) {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        }
        let can_server_act_on_viewer = uplink.sent_viewer_consent.can_server_act_on_viewer;
        self.update_viewer_access(uplink, client, connection_index, can_server_act_on_viewer);
        if !can_server_act_on_viewer {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        }
        if self
            .waiting_by_request_id
            .contains_key(&viewer_socket_request_id)
            || self
                .active_by_request_id
                .contains_key(&viewer_socket_request_id)
            || self
                .pending_connect_by_request_id
                .contains_key(&viewer_socket_request_id)
        {
            return;
        }
        let server_address = match home {
            Home::Remote { server_address, .. } => server_address.clone(),
            Home::Local { .. } => {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
                return;
            }
        };
        let (server_reference, is_listed_for_sharing) = {
            let remote_servers = &client.get_client_config().remote_servers;
            let saved_server =
                koshi_link::remote_client::find_saved_server_at_address(&server_address).ok();
            let server_reference = saved_server
                .as_ref()
                .map(|saved_server| {
                    saved_server
                        .server_name
                        .clone()
                        .unwrap_or_else(|| saved_server.server_address.clone())
                })
                .unwrap_or_else(|| server_address.clone());
            let matching_remote_server = remote_servers
                .iter()
                .find(|remote_server| remote_server.server_reference == server_reference);
            let is_listed_for_sharing = matching_remote_server.is_some_and(|remote_server| {
                remote_server
                    .share_sockets
                    .iter()
                    .any(|shared| shared == &variable_name)
            });
            (server_reference, is_listed_for_sharing)
        };
        let is_forward_ssh_agent_running =
            self.runtime_directory
                .as_ref()
                .is_some_and(|runtime_directory| {
                    koshi_ipc::endpoint::is_forward_ssh_agent_running(
                        runtime_directory,
                        &server_reference,
                    )
                });
        let local_socket_address = match find_local_viewer_socket_address(&variable_name) {
            Some(local_socket_address) => local_socket_address,
            None => {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
                return;
            }
        };
        if is_listed_for_sharing || is_forward_ssh_agent_running {
            self.spawn_local_socket_connect(
                uplink,
                connection_index,
                viewer_socket_request_id,
                local_socket_address,
            );
            return;
        }
        if !client.has_room_for_question() {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        }
        client.post_viewer_socket_request_notification(
            pane_id,
            &variable_name,
            &server_reference,
            viewer_socket_request_id,
            SystemTime::now(),
        );
        self.waiting_by_request_id.insert(
            viewer_socket_request_id,
            WaitingViewerSocket {
                connection_index,
                variable_name,
                server_reference,
                question_deadline: Instant::now() + VIEWER_SOCKET_ANSWER_TIMEOUT,
            },
        );
    }

    /// Apply the answers `client` queued since the last call, oldest first.
    pub(super) fn apply_viewer_socket_answers(&mut self, uplink: &mut Uplink, client: &mut Client) {
        for (viewer_socket_request_id, viewer_socket_answer) in client.take_viewer_socket_answers()
        {
            let Some(waiting) = self.waiting_by_request_id.remove(&viewer_socket_request_id) else {
                continue;
            };
            client.remove_viewer_socket_request_notification(viewer_socket_request_id);
            if waiting.connection_index != self.connection_index.unwrap_or(0)
                || viewer_socket_answer == ViewerSocketAnswer::DenyShareSocket
            {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
                continue;
            }
            if self.should_always_share(&viewer_socket_answer) {
                self.add_share_socket_to_config(&waiting);
                client
                    .record_shared_viewer_socket(&waiting.server_reference, &waiting.variable_name);
            }
            let Some(local_socket_address) =
                find_local_viewer_socket_address(&waiting.variable_name)
            else {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
                continue;
            };
            self.spawn_local_socket_connect(
                uplink,
                waiting.connection_index,
                viewer_socket_request_id,
                local_socket_address,
            );
        }
    }

    /// Handle the local socket connection result for `viewer_socket_request_id`.
    pub(super) fn handle_local_socket_connect_finished(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_request_id: u64,
        local_connection_result: Result<Connection, IpcError>,
    ) {
        let Some(pending_connect) = self
            .pending_connect_by_request_id
            .get(&viewer_socket_request_id)
        else {
            return;
        };
        if pending_connect.connection_index != connection_index
            || self.connection_index != Some(connection_index)
        {
            return;
        }
        self.pending_connect_by_request_id
            .remove(&viewer_socket_request_id);
        match local_connection_result {
            Ok(local_connection) => self.start_local_socket_stream(
                uplink,
                connection_index,
                viewer_socket_request_id,
                local_connection,
            ),
            Err(_) => {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            }
        }
    }

    /// Remove questions whose 30-second answer window ended.
    pub(super) fn expire_viewer_socket_questions(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        now: Instant,
    ) {
        let expired_request_ids: Vec<u64> = self
            .waiting_by_request_id
            .iter()
            .filter(|(_, waiting)| waiting.question_deadline <= now)
            .map(|(viewer_socket_request_id, _)| *viewer_socket_request_id)
            .collect();
        for viewer_socket_request_id in expired_request_ids {
            self.waiting_by_request_id.remove(&viewer_socket_request_id);
            client.remove_viewer_socket_request_notification(viewer_socket_request_id);
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
        }
    }

    /// The next instant a question expires.
    pub(super) fn compute_next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.waiting_by_request_id
            .values()
            .map(|waiting| waiting.question_deadline.saturating_duration_since(now))
            .min()
    }

    /// Forward bytes read from a local socket to the session.
    pub(super) fn handle_local_socket_bytes(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_request_id: u64,
        bytes: Vec<u8>,
    ) {
        let Some(active) = self.active_by_request_id.get(&viewer_socket_request_id) else {
            return;
        };
        if active.connection_index != connection_index {
            return;
        }
        uplink.send_viewer_socket_frame(ViewerSocketFrame::Data {
            viewer_socket_request_id,
            bytes,
        });
    }

    /// End a stream after its local socket ended.
    pub(super) fn handle_local_socket_ended(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_request_id: u64,
    ) {
        let is_active_connection = self
            .active_by_request_id
            .get(&viewer_socket_request_id)
            .is_some_and(|active| active.connection_index == connection_index);
        if !is_active_connection {
            return;
        }
        if let Some(active) = self.active_by_request_id.remove(&viewer_socket_request_id) {
            active.connection_closer.close();
            drop(active.writer_sender);
        }
        uplink.send_viewer_socket_frame(ViewerSocketFrame::End {
            viewer_socket_request_id,
        });
    }

    /// Forward one socket stream frame the session wrote to the local socket.
    pub(super) fn handle_session_socket_frame(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_frame: ViewerSocketFrame,
    ) {
        let viewer_socket_request_id = match &viewer_socket_frame {
            ViewerSocketFrame::Data {
                viewer_socket_request_id,
                ..
            }
            | ViewerSocketFrame::End {
                viewer_socket_request_id,
            } => *viewer_socket_request_id,
        };
        let is_active_connection = self
            .active_by_request_id
            .get(&viewer_socket_request_id)
            .is_some_and(|active| active.connection_index == connection_index);
        if !is_active_connection {
            return;
        }
        match viewer_socket_frame {
            ViewerSocketFrame::Data { bytes, .. } => {
                let send_failed = self
                    .active_by_request_id
                    .get(&viewer_socket_request_id)
                    .is_some_and(|active| active.writer_sender.try_send(bytes).is_err());
                if send_failed {
                    if let Some(active) =
                        self.active_by_request_id.remove(&viewer_socket_request_id)
                    {
                        active.connection_closer.close();
                        drop(active.writer_sender);
                    }
                    uplink.send_viewer_socket_frame(ViewerSocketFrame::End {
                        viewer_socket_request_id,
                    });
                }
            }
            ViewerSocketFrame::End { .. } => {
                if let Some(active) = self.active_by_request_id.remove(&viewer_socket_request_id) {
                    drop(active.writer_sender);
                }
            }
        }
    }

    /// Drop every waiting question and active local socket connection when
    /// the attachment ends.
    pub(super) fn drop_viewer_sockets(&mut self, client: &mut Client) {
        for (viewer_socket_request_id, _) in std::mem::take(&mut self.waiting_by_request_id) {
            client.remove_viewer_socket_request_notification(viewer_socket_request_id);
        }
        self.pending_connect_by_request_id.clear();
        for (_, active) in std::mem::take(&mut self.active_by_request_id) {
            active.connection_closer.close();
            drop(active.writer_sender);
        }
    }

    /// Whether an answer shares the variable for every subsequent request.
    fn should_always_share(&self, viewer_socket_answer: &ViewerSocketAnswer) -> bool {
        *viewer_socket_answer == ViewerSocketAnswer::AlwaysShareSocket
    }

    /// Add `variable_name` to `share-sockets` for the request's server.
    fn add_share_socket_to_config(&self, waiting: &WaitingViewerSocket) {
        let Some(config_directory) = &self.config_directory else {
            tracing::warn!(
                server = %waiting.server_reference,
                variable = %waiting.variable_name,
                "viewer config directory is unknown; share-sockets was not written"
            );
            return;
        };
        if let Err(config_error) = koshi_link::config::add_share_socket_to_config(
            config_directory,
            &waiting.server_reference,
            &waiting.variable_name,
        ) {
            tracing::warn!(
                %config_error,
                server = %waiting.server_reference,
                variable = %waiting.variable_name,
                "share-sockets was not written"
            );
        }
    }

    /// Open `local_socket_address` for `viewer_socket_request_id` in a
    /// background thread so the attach loop continues while it connects.
    fn spawn_local_socket_connect(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_request_id: u64,
        local_socket_address: String,
    ) {
        self.pending_connect_by_request_id.insert(
            viewer_socket_request_id,
            PendingViewerSocketConnect { connection_index },
        );
        let incoming_sender = self.incoming_sender.clone();
        let spawn_result = thread::Builder::new()
            .name("koshi-viewer-socket-connect".to_string())
            .spawn(move || {
                let local_connection_result = connect_local_viewer_socket(&local_socket_address);
                let _ = incoming_sender.send(Incoming::ViewerSocketLocalConnectFinished {
                    connection_index,
                    viewer_socket_request_id,
                    local_connection_result,
                });
            });
        if spawn_result.is_err() {
            self.pending_connect_by_request_id
                .remove(&viewer_socket_request_id);
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
        }
    }

    /// Relay `local_connection` for `viewer_socket_request_id`, then answer
    /// the session with allow.
    fn start_local_socket_stream(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_request_id: u64,
        local_connection: Connection,
    ) {
        let Ok(connection_closer) = local_connection.create_connection_closer() else {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        };
        let connection_closer = Arc::new(connection_closer);
        let (mut raw_reader, mut raw_writer) = local_connection.split_raw();
        let (writer_sender, writer_receiver) =
            mpsc::sync_channel::<Vec<u8>>(VIEWER_SOCKET_QUEUE_CHUNK_COUNT);
        let writer_closer = Arc::clone(&connection_closer);
        if thread::Builder::new()
            .name("koshi-viewer-socket-writer".to_string())
            .spawn(move || {
                while let Ok(bytes) = writer_receiver.recv() {
                    if raw_writer.write_all(&bytes).is_err() {
                        writer_closer.close();
                        return;
                    }
                    let _ = raw_writer.flush();
                }
                writer_closer.close();
            })
            .is_err()
        {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        }
        let reader_closer = Arc::clone(&connection_closer);
        let incoming_sender = self.incoming_sender.clone();
        if thread::Builder::new()
            .name("koshi-viewer-socket-reader".to_string())
            .spawn(move || {
                let mut buffer = vec![0u8; MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT];
                loop {
                    match raw_reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(byte_count) => {
                            if incoming_sender
                                .send(Incoming::ViewerSocketLocalBytes {
                                    connection_index,
                                    viewer_socket_request_id,
                                    bytes: buffer[..byte_count].to_vec(),
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(read_error) if read_error.kind() == std::io::ErrorKind::Interrupted => {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                reader_closer.close();
                let _ = incoming_sender.send(Incoming::ViewerSocketLocalEnded {
                    connection_index,
                    viewer_socket_request_id,
                });
            })
            .is_err()
        {
            connection_closer.close();
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        }
        self.active_by_request_id.insert(
            viewer_socket_request_id,
            ActiveViewerSocket {
                connection_index,
                writer_sender,
                connection_closer,
            },
        );
        send_viewer_socket_answer(uplink, viewer_socket_request_id, true);
    }
}

/// Send one viewer socket request answer to the session.
fn send_viewer_socket_answer(uplink: &mut Uplink, viewer_socket_request_id: u64, accepted: bool) {
    uplink.send_request(IpcRequestKind::ViewerSocketAnswer {
        viewer_socket_request_id,
        accepted,
    });
}

/// The value this terminal's environment holds for `variable_name`, or the
/// Windows OpenSSH agent pipe when `SSH_AUTH_SOCK` is absent.
fn find_local_viewer_socket_address(variable_name: &str) -> Option<String> {
    let environment_value = std::env::var(variable_name)
        .ok()
        .filter(|value| !value.is_empty());
    match environment_value {
        Some(value) => Some(value),
        #[cfg(windows)]
        None if variable_name == "SSH_AUTH_SOCK" => Some(r"\\.\pipe\openssh-ssh-agent".to_string()),
        None => None,
    }
}

/// Open the local socket at `socket_address`.
fn connect_local_viewer_socket(
    socket_address: &str,
) -> Result<Connection, koshi_ipc::error::IpcError> {
    #[cfg(windows)]
    let transport_address = socket_address
        .strip_prefix(r"\\.\pipe\")
        .unwrap_or(socket_address);
    #[cfg(not(windows))]
    let transport_address = socket_address;
    Connection::connect(transport_address)
}

#[cfg(test)]
mod tests;
