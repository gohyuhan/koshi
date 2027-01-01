//! Fixed viewer socket paths, the relay to the receiving terminal, and the
//! proxy to the session machine's own socket.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use koshi_core::client::ClientOrigin;
use koshi_core::ids::{ClientId, PaneId, SessionId, SubscriberId};
use koshi_host::process_tree::{list_process_records, ProcessTreeIndex};
use koshi_ipc::endpoint::{
    compute_viewer_socket_address, delete_socket_file, is_viewer_socket_path_within_limit,
};
use koshi_ipc::transport::{Connection, ConnectionCloser, Listener, RawWriter};
use koshi_ipc::viewer_socket_stream::{ViewerSocketFrame, MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT};
use koshi_observability::repeated_warning::WarningRateLimiter;

use crate::runtime::command::port_detection::list_member_process_ids_of_pane;
use crate::runtime::command::viewer_requests::ReceivingChoice;
use crate::runtime::event::RuntimeEvent;
use crate::server::Server;

const VIEWER_SOCKET_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// Gives every listener start in this process one distinct generation.
static NEXT_VIEWER_SOCKET_LISTENER_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Gives every viewer socket request in this process one distinct id.
static NEXT_VIEWER_SOCKET_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// How long a failed viewer socket accept waits before it retries.
const VIEWER_SOCKET_ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// How often a relay thread checks the listener shutdown flag while it waits
/// for the dispatcher to take one event.
const VIEWER_SOCKET_ACK_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The most byte chunks the relay queues for one socket's writer thread.
const VIEWER_SOCKET_QUEUE_CHUNK_COUNT: usize = 16;

/// One fallback proxy connection that a listener restart closes.
struct ViewerSocketProxyConnection {
    proxy_connection_id: u64,
    accepted_connection_closer: Arc<ConnectionCloser>,
    target_connection_closer: Arc<ConnectionCloser>,
}

/// Fallback proxy connections one server has open, closed before a restart
/// binds its listeners.
#[derive(Default)]
struct ViewerSocketProxyRegistry {
    next_proxy_connection_id: u64,
    is_stopped: bool,
    connections: Vec<ViewerSocketProxyConnection>,
}

impl ViewerSocketProxyRegistry {
    fn register(
        &mut self,
        accepted_connection_closer: Arc<ConnectionCloser>,
        target_connection_closer: Arc<ConnectionCloser>,
    ) -> Option<u64> {
        if self.is_stopped {
            return None;
        }
        self.next_proxy_connection_id += 1;
        let proxy_connection_id = self.next_proxy_connection_id;
        self.connections.push(ViewerSocketProxyConnection {
            proxy_connection_id,
            accepted_connection_closer,
            target_connection_closer,
        });
        Some(proxy_connection_id)
    }

    fn unregister(&mut self, proxy_connection_id: u64) {
        self.connections
            .retain(|connection| connection.proxy_connection_id != proxy_connection_id);
    }

    fn stop(&mut self) {
        self.is_stopped = true;
        let connections = std::mem::take(&mut self.connections);
        for connection in connections {
            connection.accepted_connection_closer.close();
            connection.target_connection_closer.close();
        }
    }
}

/// Viewer socket state owned by one session server.
#[derive(Default)]
pub(crate) struct ViewerSockets {
    /// The session machine's own socket for each variable, read at session
    /// start.
    pub(crate) original_socket_by_variable: HashMap<String, Option<String>>,
    /// Unix socket paths this session bound, removed at session end.
    pub(crate) bound_socket_addresses: Vec<String>,
    /// The configured variable names fixed when the listeners started.
    configured_variable_names: Vec<String>,
    /// The runtime directory the fixed socket paths use.
    runtime_directory_path: Option<std::path::PathBuf>,
    /// The session the fixed socket paths name.
    session_id: Option<SessionId>,
    /// The session inbox that accepted connections reach.
    inbox_sender: Option<mpsc::Sender<RuntimeEvent>>,
    /// The variable names this session bound a listener for.
    bound_variable_names: HashSet<String>,
    /// Whether this server has bound its viewer socket listeners.
    is_started: bool,
    /// Identifies the listeners that are running now. An accepted connection
    /// from an older listener is ignored.
    listener_generation: u64,
    /// Set when the listener threads stop accepting.
    is_listener_shut_down: Arc<AtomicBool>,
    /// The accept threads of the listeners this server bound.
    listener_thread_handles: Vec<JoinHandle<()>>,
    /// Accepted connections waiting for the viewer's answer.
    pub(crate) waiting_by_request_id: HashMap<u64, WaitingViewerSocket>,
    /// Relayed connections whose program end is open.
    pub(crate) active_by_request_id: HashMap<u64, ActiveViewerSocket>,
    /// Fallback proxy connections that a listener restart closes.
    proxy_registry: Arc<Mutex<ViewerSocketProxyRegistry>>,
}

/// An accepted program connection waiting for its viewer's answer. A thread
/// reads it from the start.
pub(crate) struct WaitingViewerSocket {
    pub(crate) client_id: ClientId,
    pub(crate) subscriber_id: SubscriberId,
    pub(crate) variable_name: String,
    pub(crate) program_connection: ProgramConnection,
    /// What the program wrote since it connected.
    pub(crate) unsent_program_bytes: Vec<u8>,
    /// Lets the reader thread read on. Held from the read that brings
    /// `unsent_program_bytes` to [`MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT`].
    pub(crate) held_acknowledgement_sender: Option<SyncSender<()>>,
    pub(crate) deadline: Instant,
}

/// The writing end of a program connection that a thread reads.
pub(crate) struct ProgramConnection {
    pub(crate) raw_writer: RawWriter,
    pub(crate) connection_closer: Arc<ConnectionCloser>,
}

impl ProgramConnection {
    /// Write the refusal of `variable_name`, then close both directions.
    fn refuse(mut self, variable_name: &str) {
        write_viewer_socket_protocol_refusal(&mut self.raw_writer, variable_name);
        let _ = self.raw_writer.flush();
        self.connection_closer.close();
    }
}

/// A relayed program connection writing bytes to the program and reading
/// bytes from it.
pub(crate) struct ActiveViewerSocket {
    pub(crate) client_id: ClientId,
    pub(crate) subscriber_id: SubscriberId,
    pub(crate) writer_sender: Option<SyncSender<Vec<u8>>>,
    pub(crate) connection_closer: Arc<ConnectionCloser>,
}

impl Server {
    /// Read the session's original sockets, bind one fixed socket per
    /// configured variable, and start one accept thread per socket.
    pub fn start_viewer_socket_listeners(
        &mut self,
        runtime_directory_path: &Path,
        session_id: SessionId,
        inbox_sender: mpsc::Sender<RuntimeEvent>,
    ) {
        if self.viewer_sockets.is_started {
            return;
        }
        self.stop_viewer_socket_listeners();
        self.viewer_sockets.proxy_registry = Default::default();
        self.viewer_sockets.listener_generation =
            NEXT_VIEWER_SOCKET_LISTENER_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.viewer_sockets.is_started = true;
        self.viewer_sockets.runtime_directory_path = Some(runtime_directory_path.to_path_buf());
        self.viewer_sockets.session_id = Some(session_id);
        self.viewer_sockets.inbox_sender = Some(inbox_sender.clone());
        self.viewer_sockets.original_socket_by_variable.clear();
        self.viewer_sockets.bound_variable_names.clear();
        let variable_names = self.config.viewer_socket_variables.clone();
        self.viewer_sockets.configured_variable_names = variable_names.clone();
        for variable_name in variable_names {
            let original_socket =
                koshi_ipc::endpoint::find_local_viewer_socket_address(&variable_name);
            self.viewer_sockets
                .original_socket_by_variable
                .insert(variable_name.clone(), original_socket);
            self.bind_viewer_socket_listener(
                runtime_directory_path,
                session_id,
                variable_name,
                inbox_sender.clone(),
            );
        }
    }

    /// Bind newly configured viewer socket variables without removing the
    /// socket paths of variables that earlier panes still name.
    pub fn update_viewer_socket_variables(&mut self) {
        let variable_names = self.config.viewer_socket_variables.clone();
        self.viewer_sockets.configured_variable_names = variable_names.clone();
        if !self.viewer_sockets.is_started {
            return;
        }
        let Some(runtime_directory_path) = self.viewer_sockets.runtime_directory_path.clone()
        else {
            return;
        };
        let Some(session_id) = self.viewer_sockets.session_id else {
            return;
        };
        let Some(inbox_sender) = self.viewer_sockets.inbox_sender.clone() else {
            return;
        };
        for variable_name in variable_names {
            if self
                .viewer_sockets
                .original_socket_by_variable
                .contains_key(&variable_name)
            {
                continue;
            }
            let original_socket =
                koshi_ipc::endpoint::find_local_viewer_socket_address(&variable_name);
            self.viewer_sockets
                .original_socket_by_variable
                .insert(variable_name.clone(), original_socket);
            self.bind_viewer_socket_listener(
                &runtime_directory_path,
                session_id,
                variable_name,
                inbox_sender.clone(),
            );
        }
    }

    fn bind_viewer_socket_listener(
        &mut self,
        runtime_directory_path: &Path,
        session_id: SessionId,
        variable_name: String,
        inbox_sender: mpsc::Sender<RuntimeEvent>,
    ) {
        let socket_address =
            compute_viewer_socket_address(runtime_directory_path, session_id, &variable_name);
        if !is_viewer_socket_path_within_limit(&socket_address) {
            return;
        }
        delete_socket_file(&socket_address);
        let listener = match Listener::bind(&socket_address) {
            Ok(listener) => listener,
            Err(bind_error) => {
                tracing::warn!(
                    variable_name = %variable_name,
                    socket_address = %socket_address,
                    error = %bind_error,
                    "viewer socket could not be bound"
                );
                return;
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(permission_error) =
                std::fs::set_permissions(&socket_address, std::fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(
                    variable_name = %variable_name,
                    socket_address = %socket_address,
                    error = %permission_error,
                    "the viewer socket could not be made private and is not served"
                );
                delete_socket_file(&socket_address);
                return;
            }
        }
        self.viewer_sockets
            .bound_socket_addresses
            .push(socket_address.clone());
        self.viewer_sockets
            .bound_variable_names
            .insert(variable_name.clone());

        let accept_variable_name = variable_name.clone();
        let accept_inbox_sender = inbox_sender;
        let accept_listener_generation = self.viewer_sockets.listener_generation;
        let is_listener_shut_down = Arc::clone(&self.viewer_sockets.is_listener_shut_down);
        let is_accept_loop_shut_down = Arc::clone(&is_listener_shut_down);
        let accept_thread = thread::Builder::new()
            .name("koshi-viewer-socket-accept".to_string())
            .spawn(move || {
                let mut accept_failure_warning = WarningRateLimiter::new();
                let (acknowledgement_sender, acknowledgement_receiver) =
                    mpsc::sync_channel::<()>(1);
                loop {
                    let connection = match listener.accept() {
                        Ok(connection) => connection,
                        Err(accept_error) => {
                            if is_accept_loop_shut_down.load(Ordering::SeqCst) {
                                break;
                            }
                            if accept_failure_warning.record_warning_if_due(Instant::now()) {
                                tracing::warn!(
                                    variable_name = %accept_variable_name,
                                    %accept_error,
                                    "the viewer socket could not accept a connection"
                                );
                            }
                            thread::sleep(VIEWER_SOCKET_ACCEPT_RETRY_DELAY);
                            continue;
                        }
                    };
                    if is_accept_loop_shut_down.load(Ordering::SeqCst) {
                        break;
                    }
                    if !matches!(connection.is_peer_same_user(), Ok(true)) {
                        continue;
                    }
                    let peer_process_id = connection.get_peer_process_id();
                    let connection_slot = Arc::new(Mutex::new(Some(connection)));
                    if accept_inbox_sender
                        .send(RuntimeEvent::ViewerSocketAccepted {
                            variable_name: accept_variable_name.clone(),
                            peer_process_id,
                            connection: connection_slot,
                            acknowledgement_sender: acknowledgement_sender.clone(),
                            listener_generation: accept_listener_generation,
                        })
                        .is_err()
                    {
                        break;
                    }
                    if !wait_for_viewer_socket_acknowledgement(
                        &acknowledgement_receiver,
                        &is_accept_loop_shut_down,
                    ) {
                        break;
                    }
                }
            });
        match accept_thread {
            Ok(handle) => self.viewer_sockets.listener_thread_handles.push(handle),
            Err(spawn_error) => {
                tracing::warn!(
                    variable_name = %variable_name,
                    error = %spawn_error,
                    "the viewer socket accept thread could not start"
                );
                self.viewer_sockets
                    .bound_variable_names
                    .remove(&variable_name);
                self.viewer_sockets
                    .bound_socket_addresses
                    .retain(|bound_address| bound_address != &socket_address);
                delete_socket_file(&socket_address);
            }
        }
    }

    /// Stop every viewer socket listener this server started, join its
    /// accept thread, and remove the Unix socket path it bound.
    pub fn remove_viewer_socket_paths(&mut self) {
        self.stop_viewer_socket_listeners();
    }

    /// Stop every viewer socket listener thread and remove its path.
    pub fn stop_viewer_socket_listeners(&mut self) {
        self.viewer_sockets
            .proxy_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stop();
        self.viewer_sockets
            .is_listener_shut_down
            .store(true, Ordering::SeqCst);
        for socket_address in self.viewer_sockets.bound_socket_addresses.clone() {
            let _ = Connection::connect(&socket_address);
        }
        for accept_thread_handle in self.viewer_sockets.listener_thread_handles.drain(..) {
            let _ = accept_thread_handle.join();
        }
        for socket_address in self.viewer_sockets.bound_socket_addresses.drain(..) {
            delete_socket_file(&socket_address);
        }
        for (_, waiting) in self.viewer_sockets.waiting_by_request_id.drain() {
            waiting.program_connection.refuse(&waiting.variable_name);
        }
        for (_, active) in self.viewer_sockets.active_by_request_id.drain() {
            active.connection_closer.close();
            drop(active.writer_sender);
        }
        self.viewer_sockets.bound_variable_names.clear();
        self.viewer_sockets.runtime_directory_path = None;
        self.viewer_sockets.session_id = None;
        self.viewer_sockets.inbox_sender = None;
        self.viewer_sockets.is_listener_shut_down = Arc::new(AtomicBool::new(false));
        self.viewer_sockets.is_started = false;
    }

    /// The wired viewer socket variable names with whether this server bound
    /// a fixed listener for each one.
    pub(crate) fn viewer_socket_environment_bindings(&self) -> Vec<(String, bool)> {
        let variable_names = if self.viewer_sockets.is_started {
            &self.viewer_sockets.configured_variable_names
        } else {
            &self.config.viewer_socket_variables
        };
        variable_names
            .iter()
            .map(|variable_name| {
                let is_bound = !self.viewer_sockets.is_started
                    || self
                        .viewer_sockets
                        .bound_variable_names
                        .contains(variable_name);
                (variable_name.clone(), is_bound)
            })
            .collect()
    }

    /// Route one accepted fixed-socket connection to its pane's receiving
    /// terminal or to the session machine's own socket.
    pub(crate) fn handle_viewer_socket_accepted(
        &mut self,
        listener_generation: u64,
        variable_name: String,
        peer_process_id: Option<u32>,
        connection_slot: Arc<Mutex<Option<Connection>>>,
    ) {
        if !self.viewer_sockets.is_started
            || listener_generation != self.viewer_sockets.listener_generation
        {
            return;
        }
        let Some(connection) = connection_slot.lock().ok().and_then(|mut slot| slot.take()) else {
            return;
        };
        let Some(pane_id) = self.find_viewer_socket_pane(peer_process_id) else {
            self.proxy_viewer_socket_connection(connection, &variable_name);
            return;
        };
        self.route_viewer_socket_for_pane(pane_id, connection, &variable_name);
    }

    /// Send one fixed-socket connection for `pane_id` to the terminal that
    /// receives that pane now, or fall back to the session machine's socket.
    fn route_viewer_socket_for_pane(
        &mut self,
        pane_id: PaneId,
        connection: Connection,
        variable_name: &str,
    ) {
        let Some(last_typist_client_id) =
            self.last_typist_client_id_by_pane_id.get(&pane_id).copied()
        else {
            self.proxy_viewer_socket_connection(connection, variable_name);
            return;
        };
        match self.select_receiving_client(pane_id, Some(last_typist_client_id)) {
            ReceivingChoice::Client(client_id) => {
                if !self.is_client_on_another_machine(pane_id, client_id) {
                    self.proxy_viewer_socket_connection(connection, variable_name);
                    return;
                }
                self.handle_viewer_socket_candidate(
                    connection,
                    variable_name.to_string(),
                    pane_id,
                    client_id,
                );
            }
            ReceivingChoice::Refused(_, _) => {
                self.proxy_viewer_socket_connection(connection, variable_name);
            }
        }
    }

    fn handle_viewer_socket_candidate(
        &mut self,
        connection: Connection,
        variable_name: String,
        pane_id: PaneId,
        selected_client_id: ClientId,
    ) {
        let Some(subscriber_id) = self.find_subscriber_id_by_client_id(selected_client_id) else {
            self.proxy_viewer_socket_connection(connection, &variable_name);
            return;
        };

        let viewer_socket_request_id = Self::allocate_viewer_socket_request_id();
        let queued = self.event_bus.try_send_viewer_socket_request(
            subscriber_id,
            viewer_socket_request_id,
            pane_id,
            variable_name.clone(),
        );
        if !queued {
            self.proxy_viewer_socket_connection(connection, &variable_name);
            return;
        }
        let Some(program_connection) =
            self.start_viewer_socket_reader(viewer_socket_request_id, connection, &variable_name)
        else {
            self.notify_viewer_socket_stream_ended(subscriber_id, viewer_socket_request_id);
            return;
        };
        self.viewer_sockets.waiting_by_request_id.insert(
            viewer_socket_request_id,
            WaitingViewerSocket {
                client_id: selected_client_id,
                subscriber_id,
                variable_name,
                program_connection,
                unsent_program_bytes: Vec::new(),
                held_acknowledgement_sender: None,
                deadline: Instant::now() + VIEWER_SOCKET_ANSWER_TIMEOUT,
            },
        );
    }

    /// Apply the viewer's answer to one open request.
    pub(crate) fn handle_viewer_socket_answer(
        &mut self,
        client_id: ClientId,
        viewer_socket_request_id: u64,
        is_accepted: bool,
    ) {
        let Some(waiting) = self
            .viewer_sockets
            .waiting_by_request_id
            .remove(&viewer_socket_request_id)
        else {
            if is_accepted {
                if let Some(subscriber_id) = self.find_subscriber_id_by_client_id(client_id) {
                    self.notify_viewer_socket_stream_ended(subscriber_id, viewer_socket_request_id);
                }
            }
            return;
        };
        if waiting.client_id != client_id {
            self.viewer_sockets
                .waiting_by_request_id
                .insert(viewer_socket_request_id, waiting);
            return;
        }
        if !is_accepted {
            waiting.program_connection.refuse(&waiting.variable_name);
            return;
        }
        if self.find_subscriber_id_by_client_id(client_id) != Some(waiting.subscriber_id) {
            waiting.program_connection.refuse(&waiting.variable_name);
            return;
        }
        let Some(inbox_sender) = self.runtime_inbox_sender.clone() else {
            waiting.program_connection.refuse(&waiting.variable_name);
            return;
        };
        self.start_viewer_socket_relay(viewer_socket_request_id, waiting, inbox_sender);
    }

    /// Close waiting and active viewer socket connections of a client that
    /// left or withdrew its consent.
    pub(crate) fn close_viewer_socket_streams_for_client(&mut self, client_id: ClientId) {
        let waiting_request_ids: Vec<u64> = self
            .viewer_sockets
            .waiting_by_request_id
            .iter()
            .filter(|(_, waiting)| waiting.client_id == client_id)
            .map(|(request_id, _)| *request_id)
            .collect();
        for request_id in waiting_request_ids {
            if let Some(waiting) = self
                .viewer_sockets
                .waiting_by_request_id
                .remove(&request_id)
            {
                waiting.program_connection.refuse(&waiting.variable_name);
            }
        }
        let active_request_ids: Vec<u64> = self
            .viewer_sockets
            .active_by_request_id
            .iter()
            .filter(|(_, active)| active.client_id == client_id)
            .map(|(request_id, _)| *request_id)
            .collect();
        for request_id in active_request_ids {
            self.close_viewer_socket_stream(request_id, true);
        }
    }

    /// Forward one frame from the viewer's local socket to the program.
    pub(crate) fn handle_viewer_socket_client_frame(
        &mut self,
        client_id: ClientId,
        viewer_socket_request_id: u64,
        frame: ViewerSocketFrame,
    ) {
        let Some(active) = self
            .viewer_sockets
            .active_by_request_id
            .get(&viewer_socket_request_id)
        else {
            return;
        };
        if active.client_id != client_id {
            return;
        }
        match frame {
            ViewerSocketFrame::Data {
                viewer_socket_request_id: _,
                bytes,
            } => {
                let Some(writer_sender) = active.writer_sender.clone() else {
                    return;
                };
                if writer_sender.try_send(bytes).is_err() {
                    self.close_viewer_socket_stream(viewer_socket_request_id, true);
                }
            }
            ViewerSocketFrame::End {
                viewer_socket_request_id: _,
            } => {
                self.finish_viewer_socket_stream(viewer_socket_request_id);
            }
        }
    }

    /// Take `bytes` that the program wrote, and let the reader thread read on
    /// through `acknowledgement_sender`.
    ///
    /// While the request waits for the viewer's answer, the bytes are kept. A
    /// request that keeps [`MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT`] bytes or more
    /// holds `acknowledgement_sender` until the viewer accepts.
    pub(crate) fn handle_viewer_socket_program_bytes(
        &mut self,
        viewer_socket_request_id: u64,
        bytes: Vec<u8>,
        acknowledgement_sender: SyncSender<()>,
    ) {
        if let Some(waiting) = self
            .viewer_sockets
            .waiting_by_request_id
            .get_mut(&viewer_socket_request_id)
        {
            waiting.unsent_program_bytes.extend(bytes);
            if waiting.unsent_program_bytes.len() >= MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT {
                waiting.held_acknowledgement_sender = Some(acknowledgement_sender);
                return;
            }
        } else {
            self.send_viewer_socket_program_bytes(viewer_socket_request_id, bytes);
        }
        let _ = acknowledgement_sender.try_send(());
    }

    /// Forward program bytes to the viewer's receiving terminal.
    fn send_viewer_socket_program_bytes(&mut self, viewer_socket_request_id: u64, bytes: Vec<u8>) {
        let Some(active) = self
            .viewer_sockets
            .active_by_request_id
            .get(&viewer_socket_request_id)
        else {
            return;
        };
        if active.writer_sender.is_none() {
            return;
        }
        let subscriber_id = active.subscriber_id;
        let sent = self.event_bus.try_send_viewer_socket_frame(
            subscriber_id,
            viewer_socket_request_id,
            ViewerSocketFrame::Data {
                viewer_socket_request_id,
                bytes,
            },
        );
        if !sent {
            self.close_viewer_socket_stream(viewer_socket_request_id, true);
        }
    }

    /// End a request that waits for the viewer's answer, or a relayed stream,
    /// after its program socket ended.
    pub(crate) fn handle_viewer_socket_program_ended(&mut self, viewer_socket_request_id: u64) {
        if let Some(waiting) = self
            .viewer_sockets
            .waiting_by_request_id
            .remove(&viewer_socket_request_id)
        {
            self.notify_viewer_socket_stream_ended(waiting.subscriber_id, viewer_socket_request_id);
            return;
        }
        self.close_viewer_socket_stream(viewer_socket_request_id, true);
    }

    /// Remove a relay whose writer thread drained every queued byte.
    pub(crate) fn handle_viewer_socket_relay_writer_finished(
        &mut self,
        viewer_socket_request_id: u64,
    ) {
        let Some(is_active_to_viewer) = self
            .viewer_sockets
            .active_by_request_id
            .get(&viewer_socket_request_id)
            .map(|active| active.writer_sender.is_some())
        else {
            return;
        };
        if is_active_to_viewer {
            self.close_viewer_socket_stream(viewer_socket_request_id, true);
        } else {
            self.viewer_sockets
                .active_by_request_id
                .remove(&viewer_socket_request_id);
        }
    }

    /// The earliest deadline of a viewer socket request that waits for an
    /// answer, or `None` when none waits.
    pub(crate) fn find_earliest_viewer_socket_deadline(&self) -> Option<Instant> {
        self.viewer_sockets
            .waiting_by_request_id
            .values()
            .map(|waiting| waiting.deadline)
            .min()
    }

    /// Refuse every viewer socket request whose answer deadline is at or
    /// before `current_time`.
    pub(crate) fn answer_overdue_viewer_sockets(&mut self, current_time: Instant) {
        let overdue_request_ids: Vec<u64> = self
            .viewer_sockets
            .waiting_by_request_id
            .iter()
            .filter(|(_, waiting)| waiting.deadline <= current_time)
            .map(|(viewer_socket_request_id, _)| *viewer_socket_request_id)
            .collect();
        for viewer_socket_request_id in overdue_request_ids {
            if let Some(waiting) = self
                .viewer_sockets
                .waiting_by_request_id
                .remove(&viewer_socket_request_id)
            {
                waiting.program_connection.refuse(&waiting.variable_name);
                self.notify_viewer_socket_stream_ended(
                    waiting.subscriber_id,
                    viewer_socket_request_id,
                );
            }
        }
    }

    fn allocate_viewer_socket_request_id() -> u64 {
        loop {
            let viewer_socket_request_id =
                NEXT_VIEWER_SOCKET_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
            if viewer_socket_request_id != 0 {
                return viewer_socket_request_id;
            }
        }
    }

    fn find_viewer_socket_pane(&self, peer_process_id: Option<u32>) -> Option<PaneId> {
        let peer_process_id = peer_process_id?;
        let process_records = list_process_records().ok()?;
        let process_tree_index = ProcessTreeIndex::build(&process_records);
        for carried_pane in self.list_live_pane_records() {
            if list_member_process_ids_of_pane(carried_pane.process_id, &process_tree_index)
                .contains(&peer_process_id)
            {
                return Some(carried_pane.pane_id);
            }
        }
        None
    }

    /// Whether `client_id` is attached to the session of `pane_id` from another
    /// machine.
    fn is_client_on_another_machine(&self, pane_id: PaneId, client_id: ClientId) -> bool {
        self.get_session_for_pane(pane_id)
            .and_then(|session| session.clients.get_client_by_id(client_id))
            .is_some_and(|client| matches!(client.get_origin(), ClientOrigin::Remote { .. }))
    }

    /// Start the thread that reads `connection`, the program end of the request
    /// `viewer_socket_request_id`. Each read waits until the dispatcher
    /// acknowledges the one before. `None` when the thread cannot start: the
    /// program reads the refusal of `variable_name`.
    fn start_viewer_socket_reader(
        &self,
        viewer_socket_request_id: u64,
        connection: Connection,
        variable_name: &str,
    ) -> Option<ProgramConnection> {
        let (Some(inbox_sender), Ok(connection_closer)) = (
            self.runtime_inbox_sender.clone(),
            connection.create_connection_closer(),
        ) else {
            send_viewer_socket_protocol_refusal(connection, variable_name);
            return None;
        };
        let connection_closer = Arc::new(connection_closer);
        let (mut raw_reader, raw_writer) = connection.split_raw();
        let program_connection = ProgramConnection {
            raw_writer,
            connection_closer: Arc::clone(&connection_closer),
        };
        let is_reader_shut_down = Arc::clone(&self.viewer_sockets.is_listener_shut_down);
        let spawn_result = thread::Builder::new()
            .name("koshi-viewer-socket-reader".to_string())
            .spawn(move || {
                let mut socket_chunk_bytes = vec![0u8; MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT];
                let (acknowledgement_sender, acknowledgement_receiver) =
                    mpsc::sync_channel::<()>(1);
                loop {
                    match raw_reader.read(&mut socket_chunk_bytes) {
                        Ok(0) => break,
                        Ok(byte_count) => {
                            if inbox_sender
                                .send(RuntimeEvent::ViewerSocketProgramBytes {
                                    viewer_socket_request_id,
                                    bytes: socket_chunk_bytes[..byte_count].to_vec(),
                                    acknowledgement_sender: acknowledgement_sender.clone(),
                                })
                                .is_err()
                            {
                                break;
                            }
                            if !wait_for_viewer_socket_acknowledgement(
                                &acknowledgement_receiver,
                                &is_reader_shut_down,
                            ) {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                connection_closer.close();
                let _ = inbox_sender.send(RuntimeEvent::ViewerSocketProgramEnded {
                    viewer_socket_request_id,
                });
            });
        if spawn_result.is_err() {
            program_connection.refuse(variable_name);
            return None;
        }
        Some(program_connection)
    }

    /// Relay the program connection of `waiting`, which the viewer accepted:
    /// start the thread that writes to it, and send the viewer what the program
    /// wrote before.
    fn start_viewer_socket_relay(
        &mut self,
        viewer_socket_request_id: u64,
        waiting: WaitingViewerSocket,
        inbox_sender: mpsc::Sender<RuntimeEvent>,
    ) {
        let WaitingViewerSocket {
            client_id,
            subscriber_id,
            variable_name,
            program_connection,
            unsent_program_bytes,
            held_acknowledgement_sender,
            ..
        } = waiting;
        let connection_closer = Arc::clone(&program_connection.connection_closer);
        let (writer_sender, writer_receiver) =
            mpsc::sync_channel::<Vec<u8>>(VIEWER_SOCKET_QUEUE_CHUNK_COUNT);
        let program_connection_slot = Arc::new(Mutex::new(Some(program_connection)));
        let writer_connection_slot = Arc::clone(&program_connection_slot);
        let spawn_result = thread::Builder::new()
            .name("koshi-viewer-socket-writer".to_string())
            .spawn(move || {
                let program_connection = writer_connection_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(mut program_connection) = program_connection {
                    while let Ok(bytes) = writer_receiver.recv() {
                        if program_connection.raw_writer.write_all(&bytes).is_err() {
                            break;
                        }
                        let _ = program_connection.raw_writer.flush();
                    }
                    program_connection.connection_closer.close();
                }
                let _ = inbox_sender.send(RuntimeEvent::ViewerSocketRelayWriterFinished {
                    viewer_socket_request_id,
                });
            });
        if spawn_result.is_err() {
            let program_connection = program_connection_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(program_connection) = program_connection {
                program_connection.refuse(&variable_name);
            }
            self.notify_viewer_socket_stream_ended(subscriber_id, viewer_socket_request_id);
            return;
        }
        self.viewer_sockets.active_by_request_id.insert(
            viewer_socket_request_id,
            ActiveViewerSocket {
                client_id,
                subscriber_id,
                writer_sender: Some(writer_sender),
                connection_closer,
            },
        );
        for chunk_bytes in unsent_program_bytes.chunks(MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT) {
            self.send_viewer_socket_program_bytes(viewer_socket_request_id, chunk_bytes.to_vec());
        }
        if let Some(acknowledgement_sender) = held_acknowledgement_sender {
            let _ = acknowledgement_sender.try_send(());
        }
    }

    /// Stop a stream after the viewer's local socket ended. The writer
    /// finishes every queued byte and closes the program connection.
    fn finish_viewer_socket_stream(&mut self, viewer_socket_request_id: u64) {
        let Some(active) = self
            .viewer_sockets
            .active_by_request_id
            .get_mut(&viewer_socket_request_id)
        else {
            return;
        };
        if let Some(writer_sender) = active.writer_sender.take() {
            drop(writer_sender);
        }
    }

    fn close_viewer_socket_stream(
        &mut self,
        viewer_socket_request_id: u64,
        should_notify_viewer_end: bool,
    ) {
        let Some(active) = self
            .viewer_sockets
            .active_by_request_id
            .remove(&viewer_socket_request_id)
        else {
            return;
        };
        if should_notify_viewer_end && active.writer_sender.is_some() {
            self.notify_viewer_socket_stream_ended(active.subscriber_id, viewer_socket_request_id);
        }
        active.connection_closer.close();
        drop(active.writer_sender);
    }

    fn notify_viewer_socket_stream_ended(
        &mut self,
        subscriber_id: SubscriberId,
        viewer_socket_request_id: u64,
    ) {
        let _ = self.event_bus.try_send_viewer_socket_frame(
            subscriber_id,
            viewer_socket_request_id,
            ViewerSocketFrame::End {
                viewer_socket_request_id,
            },
        );
    }

    fn proxy_viewer_socket_connection(&self, connection: Connection, variable_name: &str) {
        let Some(Some(original_socket)) = self
            .viewer_sockets
            .original_socket_by_variable
            .get(variable_name)
        else {
            send_viewer_socket_protocol_refusal(connection, variable_name);
            return;
        };
        let target_address = viewer_socket_transport_address(original_socket).to_owned();
        let variable_name = variable_name.to_owned();
        let connection_slot = Arc::new(Mutex::new(Some(connection)));
        let worker_connection_slot = Arc::clone(&connection_slot);
        let refused_variable_name = variable_name.clone();
        let proxy_registry = Arc::clone(&self.viewer_sockets.proxy_registry);
        let spawn_result = thread::Builder::new()
            .name("koshi-viewer-socket-proxy".to_string())
            .spawn(move || {
                let connection = worker_connection_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                let Some(connection) = connection else {
                    return;
                };
                proxy_viewer_socket_connection(
                    connection,
                    &variable_name,
                    &target_address,
                    proxy_registry,
                );
            });
        if spawn_result.is_err() {
            let connection = connection_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(connection) = connection {
                send_viewer_socket_protocol_refusal(connection, &refused_variable_name);
            }
        }
    }
}

fn proxy_viewer_socket_connection(
    connection: Connection,
    variable_name: &str,
    target_address: &str,
    proxy_registry: Arc<Mutex<ViewerSocketProxyRegistry>>,
) {
    let Ok(target_connection) = Connection::connect(target_address) else {
        send_viewer_socket_protocol_refusal(connection, variable_name);
        return;
    };
    let Ok(connection_closer) = connection.create_connection_closer() else {
        send_viewer_socket_protocol_refusal(connection, variable_name);
        return;
    };
    let Ok(target_connection_closer) = target_connection.create_connection_closer() else {
        send_viewer_socket_protocol_refusal(connection, variable_name);
        return;
    };
    let connection_closer = Arc::new(connection_closer);
    let target_connection_closer = Arc::new(target_connection_closer);
    let proxy_connection_id = proxy_registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .register(
            Arc::clone(&connection_closer),
            Arc::clone(&target_connection_closer),
        );
    let Some(proxy_connection_id) = proxy_connection_id else {
        connection_closer.close();
        target_connection_closer.close();
        return;
    };
    let unregister_proxy_connection = || {
        proxy_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unregister(proxy_connection_id);
    };
    let (accepted_reader, accepted_writer) = connection.split_raw();
    let (target_reader, target_writer) = target_connection.split_raw();
    let first_connection_closer = Arc::clone(&connection_closer);
    let first_target_connection_closer = Arc::clone(&target_connection_closer);
    let first_direction = thread::Builder::new()
        .name("koshi-viewer-socket-proxy-to-agent".to_string())
        .spawn(move || {
            copy_viewer_socket_direction(accepted_reader, target_writer);
            first_connection_closer.close();
            first_target_connection_closer.close();
        });
    if first_direction.is_err() {
        connection_closer.close();
        target_connection_closer.close();
        unregister_proxy_connection();
        return;
    }
    let second_connection_closer = Arc::clone(&connection_closer);
    let second_target_connection_closer = Arc::clone(&target_connection_closer);
    let second_direction = thread::Builder::new()
        .name("koshi-viewer-socket-proxy-to-program".to_string())
        .spawn(move || {
            copy_viewer_socket_direction(target_reader, accepted_writer);
            second_connection_closer.close();
            second_target_connection_closer.close();
        });
    if second_direction.is_err() {
        // The first direction sees its closed sockets and exits.
        connection_closer.close();
        target_connection_closer.close();
        if let Ok(first_direction) = first_direction {
            let _ = first_direction.join();
        }
        unregister_proxy_connection();
        return;
    }
    if let Ok(first_direction) = first_direction {
        let _ = first_direction.join();
    }
    if let Ok(second_direction) = second_direction {
        let _ = second_direction.join();
    }
    unregister_proxy_connection();
}

fn send_viewer_socket_protocol_refusal(connection: Connection, variable_name: &str) {
    if variable_name != "SSH_AUTH_SOCK" {
        drop(connection);
        return;
    }
    let (_raw_reader, mut raw_writer) = connection.split_raw();
    write_viewer_socket_protocol_refusal(&mut raw_writer, variable_name);
    let _ = raw_writer.flush();
}

fn write_viewer_socket_protocol_refusal(mut writer: impl Write, variable_name: &str) {
    if variable_name != "SSH_AUTH_SOCK" {
        return;
    }
    // SSH agent protocol SSH_AGENT_FAILURE: length 1, message type 5.
    let _ = writer.write_all(&[0, 0, 0, 1, 5]);
}

fn wait_for_viewer_socket_acknowledgement(
    acknowledgement_receiver: &mpsc::Receiver<()>,
    is_listener_shut_down: &AtomicBool,
) -> bool {
    loop {
        match acknowledgement_receiver.recv_timeout(VIEWER_SOCKET_ACK_POLL_INTERVAL) {
            Ok(()) => return true,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if is_listener_shut_down.load(Ordering::SeqCst) {
                    return false;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn viewer_socket_transport_address(socket_path: &str) -> &str {
    #[cfg(windows)]
    {
        socket_path
            .strip_prefix(r"\\.\pipe\")
            .unwrap_or(socket_path)
    }
    #[cfg(not(windows))]
    {
        socket_path
    }
}

fn copy_viewer_socket_direction(mut reader: impl Read, mut writer: impl Write) {
    let mut socket_chunk_bytes = vec![0u8; MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT];
    loop {
        match reader.read(&mut socket_chunk_bytes) {
            Ok(0) => break,
            Ok(byte_count) => {
                if writer.write_all(&socket_chunk_bytes[..byte_count]).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests;
