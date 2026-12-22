//! Viewer socket requests a session sends this terminal
//! (`SessionEvent::ViewerSocketRequested`): the socket choice, the question
//! the person answers, and the relay to this terminal's local socket.
//!
//! 1. A request is refused while this terminal does not allow the server to
//!    act on it, or the terminal is not remote.
//! 2. The request uses this terminal's own socket without asking when the
//!    server's `share-sockets` lists the variable. It also uses that socket
//!    for `SSH_AUTH_SOCK` while `koshi forward ssh-agent` runs for the server.
//!    A stream that uses the running command alone ends when the command
//!    stops. A stream whose variable `share-sockets` lists stays open. The
//!    viewer checks the command every 250 ms.
//! 3. Otherwise the terminal asks `Allow once`, `Always for desk` or `Deny`.
//!    `Always` adds the variable to this attachment's shared list, queues a
//!    write to `share-sockets` of the server, and allows the request. A
//!    failed write posts `share-sockets was not saved: <detail>` and leaves
//!    the config file unchanged.
//! 4. A local socket is opened before the allow answer leaves. A missing,
//!    failed or unreadable local socket answers refuse.
//! 5. Bytes cross between the request's session socket and the local socket
//!    in both directions. An end from either side ends the stream. The viewer
//!    allows at most 1 MiB of queued bytes across all viewer socket streams of
//!    one attachment. A late accepted answer after the question timeout ends
//!    its stream.
//!
//! A request that waits belongs to the connection it arrived on and removes
//! its question after 30 seconds.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::ids::PaneId;
use koshi_core::notification::NotificationSeverity;
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::IpcRequestKind;
use koshi_ipc::transport::{Connection, ConnectionCloser};
use koshi_ipc::viewer_socket_stream::{ViewerSocketFrame, MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT};

use super::{
    Home, Incoming, Uplink, ViewerSocketByteBudget, ViewerSocketBytePermit,
    ViewerSocketStreamCancellation,
};
use crate::{Client, ViewerSocketAnswer};

/// The time a viewer socket question waits for an answer.
const VIEWER_SOCKET_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The most byte chunks the local socket writer queues for one stream.
const VIEWER_SOCKET_QUEUE_CHUNK_COUNT: usize = 16;

/// The most share-socket saves the save worker queues.
const VIEWER_SOCKET_SHARE_SAVE_QUEUE_LIMIT: usize = 16;

/// How often a marker-approved stream checks that `koshi forward ssh-agent`
/// still holds its marker.
const VIEWER_SOCKET_MARKER_CHECK_INTERVAL: Duration = Duration::from_millis(250);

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
    /// The next instant marker-approved streams check their marker.
    next_forward_ssh_agent_check_at: Option<Instant>,
    /// Queued viewer socket payload bytes shared by every stream.
    viewer_socket_byte_budget: Arc<ViewerSocketByteBudget>,
    /// The bounded share-socket save worker queue.
    share_socket_save_sender: Option<mpsc::SyncSender<ViewerSocketShareSaveJob>>,
}

/// One viewer socket request whose local socket is opening.
struct PendingViewerSocketConnect {
    /// The connection the request arrived on.
    connection_index: u64,
    /// The server whose `koshi forward ssh-agent` marker approved the request.
    forward_ssh_agent_server_reference: Option<String>,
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

/// One `Always` share-socket answer's config write.
struct ViewerSocketShareSaveJob {
    /// The viewer's config folder.
    config_directory: Option<PathBuf>,
    /// The server whose `share-sockets` receives the variable.
    server_reference: String,
    /// The variable added to `share-sockets`.
    variable_name: String,
}

/// One viewer socket stream with a live local socket.
struct ActiveViewerSocket {
    /// The connection the request arrived on.
    connection_index: u64,
    /// The local socket writer thread's queue.
    writer_sender: Option<mpsc::SyncSender<Vec<u8>>>,
    /// Closes the local socket connection when the stream ends.
    connection_closer: Arc<ConnectionCloser>,
    /// The server whose `koshi forward ssh-agent` marker approved the stream.
    forward_ssh_agent_server_reference: Option<String>,
    /// Cancels this stream's local reader and wakes its byte budget wait.
    stream_cancellation: Arc<ViewerSocketStreamCancellation>,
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
            next_forward_ssh_agent_check_at: None,
            viewer_socket_byte_budget: Arc::new(ViewerSocketByteBudget::default()),
            share_socket_save_sender: None,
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
        let has_connection_changed = self.connection_index != Some(connection_index);
        let is_permission_revoked = self.can_server_act_on_viewer && !can_server_act_on_viewer;
        let has_access_changed =
            has_connection_changed || self.can_server_act_on_viewer != can_server_act_on_viewer;
        if has_access_changed {
            self.connection_index = Some(connection_index);
            self.can_server_act_on_viewer = can_server_act_on_viewer;
        }
        if !has_connection_changed && !is_permission_revoked {
            return;
        }
        let should_answer_old_connection = !has_connection_changed;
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
            active.stream_cancellation.cancel();
            active.connection_closer.close();
            drop(active.writer_sender);
            if should_answer_old_connection {
                uplink.send_viewer_socket_frame(
                    ViewerSocketFrame::End {
                        viewer_socket_request_id,
                    },
                    None,
                );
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
            active.stream_cancellation.cancel();
            active.connection_closer.close();
            drop(active.writer_sender);
            uplink.send_viewer_socket_frame(
                ViewerSocketFrame::End {
                    viewer_socket_request_id,
                },
                None,
            );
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
        let is_forward_ssh_agent_running = variable_name == "SSH_AUTH_SOCK"
            && self
                .runtime_directory
                .as_ref()
                .is_some_and(|runtime_directory| {
                    koshi_ipc::endpoint::is_forward_ssh_agent_running(
                        runtime_directory,
                        &server_reference,
                    )
                });
        let local_socket_address =
            match koshi_ipc::endpoint::find_local_viewer_socket_address(&variable_name) {
                Some(local_socket_address) => local_socket_address,
                None => {
                    send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
                    return;
                }
            };
        if is_listed_for_sharing || is_forward_ssh_agent_running {
            let forward_ssh_agent_server_reference = (is_forward_ssh_agent_running
                && !is_listed_for_sharing)
                .then(|| server_reference.clone());
            self.spawn_local_socket_connect(
                uplink,
                connection_index,
                viewer_socket_request_id,
                local_socket_address,
                forward_ssh_agent_server_reference,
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
                self.queue_share_socket_save(client, &waiting);
                client
                    .record_shared_viewer_socket(&waiting.server_reference, &waiting.variable_name);
            }
            let Some(local_socket_address) =
                koshi_ipc::endpoint::find_local_viewer_socket_address(&waiting.variable_name)
            else {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
                continue;
            };
            self.spawn_local_socket_connect(
                uplink,
                waiting.connection_index,
                viewer_socket_request_id,
                local_socket_address,
                None,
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
        let Some(pending_connect) = self
            .pending_connect_by_request_id
            .remove(&viewer_socket_request_id)
        else {
            return;
        };
        match local_connection_result {
            Ok(local_connection) => self.start_local_socket_stream(
                uplink,
                connection_index,
                viewer_socket_request_id,
                local_connection,
                pending_connect.forward_ssh_agent_server_reference,
            ),
            Err(_) => {
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            }
        }
    }

    /// End marker-approved streams whose `koshi forward ssh-agent` command
    /// stopped holding its marker.
    pub(super) fn expire_ended_forward_ssh_agent_streams(
        &mut self,
        uplink: &mut Uplink,
        now: Instant,
    ) {
        let Some(next_check_at) = self.next_forward_ssh_agent_check_at else {
            return;
        };
        if now < next_check_at {
            return;
        }
        let mut ended_server_references: BTreeSet<String> = BTreeSet::new();
        let mut marker_server_references: BTreeSet<&String> = BTreeSet::new();
        marker_server_references.extend(
            self.pending_connect_by_request_id
                .values()
                .filter_map(|stream| stream.forward_ssh_agent_server_reference.as_ref()),
        );
        marker_server_references.extend(
            self.active_by_request_id
                .values()
                .filter_map(|stream| stream.forward_ssh_agent_server_reference.as_ref()),
        );
        for server_reference in marker_server_references {
            let is_running = self
                .runtime_directory
                .as_ref()
                .is_some_and(|runtime_directory| {
                    koshi_ipc::endpoint::is_forward_ssh_agent_running(
                        runtime_directory,
                        server_reference,
                    )
                });
            if !is_running {
                ended_server_references.insert(server_reference.clone());
            }
        }
        let refused_request_ids: Vec<u64> = self
            .pending_connect_by_request_id
            .iter()
            .filter(|(_, pending)| {
                pending
                    .forward_ssh_agent_server_reference
                    .as_ref()
                    .is_some_and(|server_reference| {
                        ended_server_references.contains(server_reference)
                    })
            })
            .map(|(viewer_socket_request_id, _)| *viewer_socket_request_id)
            .collect();
        for viewer_socket_request_id in refused_request_ids {
            self.pending_connect_by_request_id
                .remove(&viewer_socket_request_id);
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
        }
        let ended_request_ids: Vec<u64> = self
            .active_by_request_id
            .iter()
            .filter(|(_, active)| {
                active
                    .forward_ssh_agent_server_reference
                    .as_ref()
                    .is_some_and(|server_reference| {
                        ended_server_references.contains(server_reference)
                    })
            })
            .map(|(viewer_socket_request_id, _)| *viewer_socket_request_id)
            .collect();
        for viewer_socket_request_id in ended_request_ids {
            if let Some(active) = self.active_by_request_id.remove(&viewer_socket_request_id) {
                active.stream_cancellation.cancel();
                active.connection_closer.close();
                drop(active.writer_sender);
                uplink.send_viewer_socket_frame(
                    ViewerSocketFrame::End {
                        viewer_socket_request_id,
                    },
                    None,
                );
            }
        }
        let has_marker_stream = self.has_forward_ssh_agent_marker_stream();
        self.next_forward_ssh_agent_check_at =
            has_marker_stream.then(|| now + VIEWER_SOCKET_MARKER_CHECK_INTERVAL);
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

    fn has_forward_ssh_agent_marker_stream(&self) -> bool {
        self.pending_connect_by_request_id
            .values()
            .any(|stream| stream.forward_ssh_agent_server_reference.is_some())
            || self
                .active_by_request_id
                .values()
                .any(|stream| stream.forward_ssh_agent_server_reference.is_some())
    }

    /// The next instant a question expires.
    pub(super) fn compute_next_wakeup(&self, now: Instant) -> Option<Duration> {
        let next_question = self
            .waiting_by_request_id
            .values()
            .map(|waiting| waiting.question_deadline.saturating_duration_since(now))
            .min();
        let has_marker_stream = self.has_forward_ssh_agent_marker_stream();
        let next_marker_check = self
            .next_forward_ssh_agent_check_at
            .filter(|_| has_marker_stream)
            .map(|check_at| check_at.saturating_duration_since(now));
        match (next_question, next_marker_check) {
            (Some(question_duration), Some(marker_duration)) => {
                Some(question_duration.min(marker_duration))
            }
            (question_duration, marker_duration) => question_duration.or(marker_duration),
        }
    }

    /// Forward bytes read from a local socket to the session.
    pub(super) fn handle_local_socket_bytes(
        &mut self,
        uplink: &mut Uplink,
        connection_index: u64,
        viewer_socket_request_id: u64,
        bytes: Vec<u8>,
        byte_permit: ViewerSocketBytePermit,
    ) {
        let Some(active) = self.active_by_request_id.get(&viewer_socket_request_id) else {
            return;
        };
        if active.connection_index != connection_index || active.writer_sender.is_none() {
            return;
        }
        uplink.send_viewer_socket_frame(
            ViewerSocketFrame::Data {
                viewer_socket_request_id,
                bytes,
            },
            Some(byte_permit),
        );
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
        let Some(active) = self.active_by_request_id.get_mut(&viewer_socket_request_id) else {
            return;
        };
        let Some(writer_sender) = active.writer_sender.take() else {
            return;
        };
        drop(writer_sender);
        uplink.send_viewer_socket_frame(
            ViewerSocketFrame::End {
                viewer_socket_request_id,
            },
            None,
        );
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
            if matches!(viewer_socket_frame, ViewerSocketFrame::End { .. })
                && self
                    .pending_connect_by_request_id
                    .get(&viewer_socket_request_id)
                    .is_some_and(|pending| pending.connection_index == connection_index)
            {
                self.pending_connect_by_request_id
                    .remove(&viewer_socket_request_id);
                send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            }
            return;
        }
        match viewer_socket_frame {
            ViewerSocketFrame::Data { bytes, .. } => {
                let send_failed = self
                    .active_by_request_id
                    .get(&viewer_socket_request_id)
                    .is_some_and(|active| {
                        active
                            .writer_sender
                            .as_ref()
                            .is_some_and(|writer_sender| writer_sender.try_send(bytes).is_err())
                    });
                if send_failed {
                    if let Some(active) =
                        self.active_by_request_id.remove(&viewer_socket_request_id)
                    {
                        active.stream_cancellation.cancel();
                        active.connection_closer.close();
                        drop(active.writer_sender);
                    }
                    uplink.send_viewer_socket_frame(
                        ViewerSocketFrame::End {
                            viewer_socket_request_id,
                        },
                        None,
                    );
                }
            }
            ViewerSocketFrame::End { .. } => {
                if let Some(active) = self.active_by_request_id.get_mut(&viewer_socket_request_id) {
                    if let Some(writer_sender) = active.writer_sender.take() {
                        drop(writer_sender);
                    }
                    active.stream_cancellation.cancel();
                }
            }
        }
    }

    /// Remove a local socket stream after its writer thread drained the
    /// queued bytes or failed to write them.
    pub(super) fn handle_local_socket_writer_finished(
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
        let Some(active) = self.active_by_request_id.remove(&viewer_socket_request_id) else {
            return;
        };
        let should_notify_server = active.writer_sender.is_some();
        active.stream_cancellation.cancel();
        active.connection_closer.close();
        drop(active.writer_sender);
        if should_notify_server {
            uplink.send_viewer_socket_frame(
                ViewerSocketFrame::End {
                    viewer_socket_request_id,
                },
                None,
            );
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
            active.stream_cancellation.cancel();
            active.connection_closer.close();
            drop(active.writer_sender);
        }
    }

    /// Whether an answer shares the variable for every subsequent request.
    fn should_always_share(&self, viewer_socket_answer: &ViewerSocketAnswer) -> bool {
        *viewer_socket_answer == ViewerSocketAnswer::AlwaysShareSocket
    }

    /// Queue the `share-sockets` config write for `waiting`.
    fn queue_share_socket_save(&mut self, client: &mut Client, waiting: &WaitingViewerSocket) {
        let incoming_sender = self.incoming_sender.clone();
        let share_socket_save_sender = self
            .share_socket_save_sender
            .get_or_insert_with(|| start_viewer_socket_share_save_worker(incoming_sender));
        let job = ViewerSocketShareSaveJob {
            config_directory: self.config_directory.clone(),
            server_reference: waiting.server_reference.clone(),
            variable_name: waiting.variable_name.clone(),
        };
        if share_socket_save_sender.try_send(job).is_err() {
            tracing::warn!(
                server = %waiting.server_reference,
                variable = %waiting.variable_name,
                "the viewer socket save worker queue refused a save"
            );
            post_share_socket_save_failure(
                client,
                Some("the share-socket save queue refused the request"),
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
        forward_ssh_agent_server_reference: Option<String>,
    ) {
        if forward_ssh_agent_server_reference.is_some() {
            self.next_forward_ssh_agent_check_at =
                Some(Instant::now() + VIEWER_SOCKET_MARKER_CHECK_INTERVAL);
        }
        self.pending_connect_by_request_id.insert(
            viewer_socket_request_id,
            PendingViewerSocketConnect {
                connection_index,
                forward_ssh_agent_server_reference,
            },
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
        forward_ssh_agent_server_reference: Option<String>,
    ) {
        let Ok(connection_closer) = local_connection.create_connection_closer() else {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        };
        let connection_closer = Arc::new(connection_closer);
        let stream_cancellation = Arc::new(ViewerSocketStreamCancellation::new(Arc::clone(
            &self.viewer_socket_byte_budget,
        )));
        let reader_cancellation = Arc::clone(&stream_cancellation);
        let (mut raw_reader, mut raw_writer) = local_connection.split_raw();
        let (writer_sender, writer_receiver) =
            mpsc::sync_channel::<Vec<u8>>(VIEWER_SOCKET_QUEUE_CHUNK_COUNT);
        let writer_closer = Arc::clone(&connection_closer);
        let writer_incoming_sender = self.incoming_sender.clone();
        if thread::Builder::new()
            .name("koshi-viewer-socket-writer".to_string())
            .spawn(move || {
                while let Ok(bytes) = writer_receiver.recv() {
                    if raw_writer.write_all(&bytes).is_err() {
                        break;
                    }
                    let _ = raw_writer.flush();
                }
                writer_closer.close();
                let _ = writer_incoming_sender.send(Incoming::ViewerSocketLocalWriterFinished {
                    connection_index,
                    viewer_socket_request_id,
                });
            })
            .is_err()
        {
            send_viewer_socket_answer(uplink, viewer_socket_request_id, false);
            return;
        }
        let incoming_sender = self.incoming_sender.clone();
        if thread::Builder::new()
            .name("koshi-viewer-socket-reader".to_string())
            .spawn(move || {
                let mut socket_chunk_bytes = vec![0u8; MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT];
                loop {
                    if reader_cancellation.is_cancelled() {
                        break;
                    }
                    match raw_reader.read(&mut socket_chunk_bytes) {
                        Ok(0) => break,
                        Ok(byte_count) => {
                            let Some(byte_permit) =
                                reader_cancellation.acquire_byte_permit(byte_count)
                            else {
                                break;
                            };
                            if incoming_sender
                                .send(Incoming::ViewerSocketLocalBytes {
                                    connection_index,
                                    viewer_socket_request_id,
                                    bytes: socket_chunk_bytes[..byte_count].to_vec(),
                                    byte_permit,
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
                writer_sender: Some(writer_sender),
                connection_closer,
                forward_ssh_agent_server_reference,
                stream_cancellation,
            },
        );
        send_viewer_socket_answer(uplink, viewer_socket_request_id, true);
    }
}

/// Send one viewer socket request answer to the session.
fn send_viewer_socket_answer(
    uplink: &mut Uplink,
    viewer_socket_request_id: u64,
    is_accepted: bool,
) {
    uplink.send_request(IpcRequestKind::ViewerSocketAnswer {
        viewer_socket_request_id,
        is_accepted,
    });
}

/// Post `share_socket_save_failure_detail` on `client` as a `Warning`
/// `share-sockets was not saved: <detail>`.
pub(super) fn post_share_socket_save_failure(
    client: &mut Client,
    share_socket_save_failure_detail: Option<&str>,
) {
    if let Some(share_socket_save_failure_detail) = share_socket_save_failure_detail {
        client.post_core_notification(
            NotificationSeverity::Warning,
            &format!("share-sockets was not saved: {share_socket_save_failure_detail}"),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }
}

/// Start the bounded worker that writes `Always` viewer socket choices.
fn start_viewer_socket_share_save_worker(
    incoming_sender: mpsc::SyncSender<Incoming>,
) -> mpsc::SyncSender<ViewerSocketShareSaveJob> {
    let (share_socket_save_sender, share_socket_save_receiver) =
        mpsc::sync_channel::<ViewerSocketShareSaveJob>(VIEWER_SOCKET_SHARE_SAVE_QUEUE_LIMIT);
    let spawn_result = thread::Builder::new()
        .name("koshi-viewer-socket-share-save".to_string())
        .spawn(move || {
            while let Ok(job) = share_socket_save_receiver.recv() {
                let share_socket_save_failure_detail = save_share_socket_to_config(
                    job.config_directory.as_deref(),
                    &job.server_reference,
                    &job.variable_name,
                );
                let _ = incoming_sender.send(Incoming::ViewerSocketShareSaveFinished {
                    share_socket_save_failure_detail,
                });
            }
        });
    if let Err(spawn_error) = spawn_result {
        tracing::warn!(%spawn_error, "could not start the viewer socket share-save worker");
    }
    share_socket_save_sender
}

/// Add `variable_name` to `share-sockets` for `server_reference` in the
/// `koshi.kdl` of `config_directory`, and return the failure text, or `None`
/// once it is there.
fn save_share_socket_to_config(
    config_directory: Option<&Path>,
    server_reference: &str,
    variable_name: &str,
) -> Option<String> {
    let Some(config_directory) = config_directory else {
        return Some("this machine has no config folder".to_string());
    };
    koshi_link::config::add_share_socket_to_config(
        config_directory,
        server_reference,
        variable_name,
    )
    .err()
    .map(|config_error| config_error.to_string())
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
