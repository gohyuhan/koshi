//! What the integration tests in this directory share: building a server over
//! a fake PTY backend, seeding a headless session on it, serving its control
//! socket from the real accept loop, running the per-session server's loop on
//! the test thread, and the requests a test sends over a connection.
//!
//! A socket-level test runs the shape the per-session server process runs in:
//! a headless session seeded with no client, its inbox drained and its frames
//! pushed on the thread that owns the server, and the socket answered by the
//! real accept loop. The exchange with the socket runs on its own thread while
//! the test thread runs the dispatcher.
//!
//! Every test binary declaring `mod common;` compiles all of it, and no single
//! binary uses every helper, so an unused one is allowed here.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use koshi_config::layer::PartialKoshiConfig;
use koshi_core::client::ClientOrigin;
use koshi_core::command::{
    Command, CommandEnvelope, CommandResult, CommandSource, NewPaneArgs, NewPanePlacement,
};
use koshi_core::discovery::SessionOverview;
use koshi_core::event::Event;
use koshi_core::geometry::{Direction, PaneArea, Size};
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId, TabId};
use koshi_core::mouse::MouseTracking;
use koshi_core::notification::NotificationQueue;
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::{
    ConnectionToken, GraphicsCapabilities, IpcRequest, IpcRequestKind, IpcResponse, IpcResult,
    RemoteCaller, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use koshi_ipc::transport::Connection;
use koshi_pty::backend::state::PtyBackend;
use koshi_runtime::ipc_server::IpcServer;
use koshi_runtime::runtime::driver::DispatchPassOutcome;
use koshi_runtime::runtime::event::RuntimeEvent;
use koshi_runtime::runtime::painted_update::{
    PaintedUpdateReceiver, ReceivedPaintedFrame, SessionFrame,
};
use koshi_runtime::runtime::pty_inbox::InboxSink;
use koshi_runtime::server::Server;
use koshi_test_support::fake_pty::FakePtyBackend;
use koshi_test_support::fixtures::{
    build_accepted_hello_result, build_paint_report_request, send_attach_answer_received,
    send_committed_request,
};

/// The terminal size the seeded session is bootstrapped at, before any client
/// attaches.
pub const TEST_VIEWPORT_SIZE: Size = Size {
    column_count: 80,
    row_count: 24,
};

/// The display name the seeded session carries.
pub const TEST_SESSION_NAME: &str = "workspace";

/// How long a test waits on work another thread does, such as a detach the
/// serving thread has yet to notice or an event frame in flight, before it
/// fails.
pub const TEST_WAIT_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// Sends [`RuntimeEvent::Quit`] when the exchange thread ends, on the way out
/// of a failed assertion as well as a clean return. The dispatcher stops on
/// that event.
struct DispatcherStopGuard(Sender<RuntimeEvent>);

impl Drop for DispatcherStopGuard {
    fn drop(&mut self) {
        let _ = self.0.send(RuntimeEvent::Quit);
    }
}

/// A seeded headless session serving its control socket, with an exchange
/// running against that socket on its own thread.
pub struct ServedTestSession<ExchangeResult> {
    pub server: Server,
    fake_pty_backend: Arc<FakePtyBackend>,
    ipc_server: IpcServer,
    runtime_directory: PathBuf,
    exchange_thread: JoinHandle<(Vec<Connection>, ExchangeResult)>,
}

impl<ExchangeResult> ServedTestSession<ExchangeResult> {
    /// Join the exchange thread, close the connections it handed back, stop
    /// serving, and remove the runtime directory. Returns the server, the fake
    /// backend, and the exchange's own value.
    pub fn finish(self) -> (Server, Arc<FakePtyBackend>, ExchangeResult) {
        let (open_connections, exchange_result) =
            self.exchange_thread.join().expect("the exchange finished");
        drop(open_connections);
        self.ipc_server.shutdown();
        let _ = std::fs::remove_dir_all(&self.runtime_directory);
        (self.server, self.fake_pty_backend, exchange_result)
    }
}

/// A fresh fake PTY backend that delivers each pane's output and exit into a
/// new runtime inbox, a sender into that inbox, and the inbox's receiver.
pub fn build_fake_pty_backend_with_inbox() -> (
    Arc<FakePtyBackend>,
    Sender<RuntimeEvent>,
    mpsc::Receiver<RuntimeEvent>,
) {
    let (runtime_event_sender, runtime_event_receiver) = mpsc::channel();
    let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender.clone()),
    )));
    (
        fake_pty_backend,
        runtime_event_sender,
        runtime_event_receiver,
    )
}

/// A server over a fresh fake PTY backend that delivers each pane's output and
/// exit into the server's inbox, that backend, and a sender into the same
/// inbox.
pub fn build_server_with_fake_pty_backend() -> (Server, Arc<FakePtyBackend>, Sender<RuntimeEvent>) {
    let (fake_pty_backend, runtime_event_sender, runtime_event_receiver) =
        build_fake_pty_backend_with_inbox();
    let pty_backend: Arc<dyn PtyBackend> = fake_pty_backend.clone();
    let server = Server::from_runtime_parts(pty_backend, runtime_event_receiver, Arc::default());
    (server, fake_pty_backend, runtime_event_sender)
}

/// Seed a session named [`TEST_SESSION_NAME`] on `server`, holding one tab with
/// one shell pane, as the session server does, then attach a fresh local
/// client to that tab with a [`TEST_VIEWPORT_SIZE`] terminal. Returns the
/// client's id.
pub fn create_session_with_attached_client(server: &mut Server) -> ClientId {
    let session_id = SessionId::new();
    server
        .bootstrap_session(
            session_id,
            TEST_SESSION_NAME.to_string(),
            TEST_VIEWPORT_SIZE,
            SystemTime::UNIX_EPOCH,
        )
        .expect("seed the session");
    let tab_id = *server.list_sessions()[&session_id]
        .tabs
        .keys()
        .next()
        .expect("the seeded tab");
    let client_id = ClientId::new();
    let _ = server.handle_client_attach(
        session_id,
        client_id,
        TEST_VIEWPORT_SIZE,
        None,
        false,
        tab_id,
        None,
        true,
        SystemTime::UNIX_EPOCH,
        ClientOrigin::Local { is_same_user: true },
        None,
        None,
    );
    client_id
}

/// Apply `startup_config` (`None` keeps the built-in defaults), seed a headless
/// session under a fake PTY backend, and serve it with
/// [`start_serving_test_session`].
pub fn start_test_session<ExchangeResult: Send + 'static>(
    session_label: &str,
    startup_config: Option<PartialKoshiConfig>,
    run_exchange: impl FnOnce(PathBuf, SessionId, Arc<FakePtyBackend>) -> (Vec<Connection>, ExchangeResult)
        + Send
        + 'static,
) -> ServedTestSession<ExchangeResult> {
    let session_id = SessionId::new();
    let (mut server, fake_pty_backend, runtime_event_sender) = build_server_with_fake_pty_backend();
    server.load_startup_config(startup_config);
    server
        .bootstrap_session(
            session_id,
            TEST_SESSION_NAME.to_string(),
            TEST_VIEWPORT_SIZE,
            SystemTime::UNIX_EPOCH,
        )
        .expect("seed the session");
    start_serving_test_session(
        session_label,
        server,
        fake_pty_backend,
        runtime_event_sender,
        session_id,
        run_exchange,
    )
}

/// Serve `session_id`'s control socket for `server` from a directory named
/// for `session_label`, and start `run_exchange` against that socket on its
/// own thread. `runtime_event_sender` sends into `server`'s inbox, and
/// `fake_pty_backend` is the backend `server` drives.
///
/// `run_exchange` receives the runtime directory and the session id, the two
/// facts it needs to find and open the socket, and the fake backend, which
/// makes a pane's program write output or exit while the session runs. It
/// hands back the connections it wants left open alongside its own value. A
/// connection dropped while the dispatcher is still running detaches its
/// client. The connections handed back close only in
/// [`ServedTestSession::finish`]. The exchange thread sends
/// [`RuntimeEvent::Quit`] when it ends.
pub fn start_serving_test_session<ExchangeResult: Send + 'static>(
    session_label: &str,
    server: Server,
    fake_pty_backend: Arc<FakePtyBackend>,
    runtime_event_sender: Sender<RuntimeEvent>,
    session_id: SessionId,
    run_exchange: impl FnOnce(PathBuf, SessionId, Arc<FakePtyBackend>) -> (Vec<Connection>, ExchangeResult)
        + Send
        + 'static,
) -> ServedTestSession<ExchangeResult> {
    // The Unix base is `/tmp`, which keeps the socket path under the
    // `sun_path` length limit.
    #[cfg(unix)]
    let socket_path_base = PathBuf::from("/tmp");
    #[cfg(windows)]
    let socket_path_base = std::env::temp_dir();
    let runtime_directory = socket_path_base.join(format!(
        "koshi-runtime-test-{}-{session_label}",
        std::process::id()
    ));

    let ipc_server = IpcServer::start(
        &runtime_directory,
        session_id,
        runtime_event_sender.clone(),
        Arc::clone(server.get_recent_event_ring()),
        None,
        None,
        None,
    )
    .expect("start serving");

    let exchange_runtime_directory = runtime_directory.clone();
    let exchange_fake_pty_backend = fake_pty_backend.clone();
    let exchange_thread = std::thread::spawn(move || {
        let _dispatcher_stop_guard = DispatcherStopGuard(runtime_event_sender);
        run_exchange(
            exchange_runtime_directory,
            session_id,
            exchange_fake_pty_backend,
        )
    });

    ServedTestSession {
        server,
        fake_pty_backend,
        ipc_server,
        runtime_directory,
        exchange_thread,
    }
}

/// Run `run_exchange` against a session from [`start_test_session`] while this
/// thread runs it with [`run_served_test_session`].
pub fn serve_test_session<ExchangeResult: Send + 'static>(
    session_label: &str,
    run_exchange: impl FnOnce(PathBuf, SessionId, Arc<FakePtyBackend>) -> (Vec<Connection>, ExchangeResult)
        + Send
        + 'static,
) -> (Server, Arc<FakePtyBackend>, ExchangeResult) {
    run_served_test_session(start_test_session(session_label, None, run_exchange))
}

/// Drain `served_test_session`'s runtime inbox on this thread and push each
/// attached client its frames, one dispatch pass at a time, until the inbox
/// closes or a quit event arrives, then finish it.
///
/// Returns, once the exchange is done, the server and the fake backend as the
/// exchange left them, and the value the exchange produced.
pub fn run_served_test_session<ExchangeResult>(
    mut served_test_session: ServedTestSession<ExchangeResult>,
) -> (Server, Arc<FakePtyBackend>, ExchangeResult) {
    while served_test_session.server.run_dispatch_pass() == DispatchPassOutcome::Served {}
    served_test_session.finish()
}

/// Connect to the socket the endpoint file advertises and complete the Hello
/// of a caller on this machine. The returned connection accepts every other
/// request kind.
pub fn open_session_connection(runtime_directory: &Path, session_id: SessionId) -> Connection {
    open_session_connection_saying(runtime_directory, session_id, None)
}

/// [`open_session_connection`] completing the Hello the router sends for a
/// caller on another machine: the endpoint file's token, and a
/// `remote_caller` naming `granted_identity` as the identity of a grant that
/// reaches one session. A client attached on the connection is remote, and
/// takes its label from `granted_identity`.
pub fn open_remote_session_connection(
    runtime_directory: &Path,
    session_id: SessionId,
    granted_identity: &str,
) -> Connection {
    open_session_connection_saying(runtime_directory, session_id, Some(granted_identity))
}

/// Connect to the socket the endpoint file advertises and complete the Hello.
/// `Some(granted_identity)` sends a `remote_caller` naming it, with a grant
/// that reaches one session and the transfer ticket `ticket`; `None` sends a
/// caller on this machine.
fn open_session_connection_saying(
    runtime_directory: &Path,
    session_id: SessionId,
    granted_identity: Option<&str>,
) -> Connection {
    open_session_connection_as(
        runtime_directory,
        session_id,
        granted_identity.map(|granted_identity| RemoteCaller {
            granted_identity: granted_identity.to_string(),
            grant_token_hash: "a".repeat(64),
            has_whole_machine_grant: false,
            transfer_ticket: Some(ConnectionToken::from_secret("ticket")),
            grant_expires_at: None,
        }),
    )
}

/// Connect to the socket the endpoint file advertises and complete the Hello
/// of `remote_caller`, or of a caller on this machine for `None`.
pub fn open_session_connection_as(
    runtime_directory: &Path,
    session_id: SessionId,
    remote_caller: Option<RemoteCaller>,
) -> Connection {
    let endpoint_file = EndpointFile::load_from_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    ))
    .expect("endpoint file readable");
    let mut ipc_connection = Connection::connect(&endpoint_file.socket_address).expect("connect");
    ipc_connection
        .send(&IpcRequest {
            request_id: 1,
            request_kind: IpcRequestKind::Hello {
                minimum_protocol_version: MIN_PROTOCOL_VERSION,
                maximum_protocol_version: PROTOCOL_VERSION,
                connection_token: endpoint_file.connection_token,
                remote_caller,
            },
        })
        .expect("send hello");
    let hello_response: IpcResponse = ipc_connection.recv().expect("hello reply");
    assert_eq!(hello_response.answer_result, build_accepted_hello_result());
    ipc_connection
}

/// What an `Attached` reply carried.
pub struct AttachedTestClient {
    /// The client the session minted or handed back.
    pub client_id: ClientId,
    /// The session the client joined.
    pub session_id: SessionId,
    /// The session's notification queue as the reply carried it.
    pub notification_queue: NotificationQueue,
    /// The secret the attach minted. An attach that presents it takes this
    /// attach's view or record back.
    pub resume_token: Option<ConnectionToken>,
    /// The pane region the session holds for the client, as the attach
    /// reported it.
    pub pane_area: Option<PaneArea>,
    /// The last input the session took from the client over every connection
    /// of its attachment. `None` for a new client.
    pub last_taken_request_id: Option<u64>,
}

/// Attach on `ipc_connection` reporting `viewport_size`, no pane area and no
/// claim, send the attach answer receipt under `request_id + 1`
/// ([`send_attach_answer_received`]), and return what the reply carried. The
/// connection carries only the client's event stream afterwards.
pub fn attach_test_client(
    ipc_connection: &mut Connection,
    request_id: u64,
    viewport_size: Size,
) -> AttachedTestClient {
    let attached_test_client =
        send_test_attach(ipc_connection, request_id, viewport_size, None, None, None);
    send_attach_answer_received(ipc_connection, request_id + 1);
    attached_test_client
}

/// Attach on `ipc_connection` reporting `viewport_size` and `pane_area`,
/// naming `resume_client_id` and presenting `resume_token`, with
/// `Prepare` and `Commit`, and return what the reply carried. Panics unless
/// the reply is `Attached` and answers `request_id`. Sends no attach answer
/// receipt.
pub fn send_test_attach(
    ipc_connection: &mut Connection,
    request_id: u64,
    viewport_size: Size,
    pane_area: Option<PaneArea>,
    resume_client_id: Option<ClientId>,
    resume_token: Option<ConnectionToken>,
) -> AttachedTestClient {
    send_committed_request(
        ipc_connection,
        IpcRequest {
            request_id,
            request_kind: IpcRequestKind::Attach {
                viewport_size,
                resume_client_id,
                resume_token,
                pane_area,
                can_pan_panes: false,
                graphics_capabilities: GraphicsCapabilities::default(),
                cell_size: None,
                link_timeout_ms: None,
                max_frames_per_second: 60,
                placement_preview_target: None,
                painted_input_view: None,
                is_viewer_local_input_mode_on: false,
                viewer_consent: koshi_ipc::protocol::ViewerConsent {
                    can_server_act_on_viewer: false,
                    should_auto_forward_ports: false,
                    can_server_write_clipboard: true,
                    should_show_system_notifications: false,
                },
            },
        },
    );
    let attach_response: IpcResponse = ipc_connection.recv().expect("attach reply");
    assert_eq!(attach_response.request_id, Some(request_id));
    let IpcResult::Attached {
        client_id,
        session_id,
        notification_queue,
        held_panes: _,
        resume_token,
        pane_area,
        client_origin: _,
        session_os_family: _,
        last_taken_request_id,
        session_uptime: _,
    } = attach_response.answer_result
    else {
        panic!(
            "expected an attach reply, got {:?}",
            attach_response.answer_result
        );
    };
    AttachedTestClient {
        client_id,
        session_id,
        notification_queue,
        resume_token,
        pane_area,
        last_taken_request_id,
    }
}

/// Split `source_pane_id` over `ipc_connection` on behalf of `client_id`, with
/// the new pane to the right, and return the new pane's id.
pub fn create_right_split_pane(
    ipc_connection: &mut Connection,
    session_id: SessionId,
    source_pane_id: PaneId,
    client_id: ClientId,
    request_id: u64,
) -> PaneId {
    let command = Command::NewPane(NewPaneArgs {
        placement: NewPanePlacement::Split {
            source_pane_id: Some(source_pane_id),
            tab_reference: None,
            direction: Direction::Right,
        },
        working_directory: None,
        spawn_spec: None,
        client_id: Some(client_id),
    });
    submit_test_command(ipc_connection, session_id, command, request_id)
        .iter()
        .find_map(|emitted_event| match emitted_event {
            Event::PaneCreated(pane_created) => Some(pane_created.pane_id),
            _ => None,
        })
        .expect("the split reports the new pane")
}

/// What the session reports about itself over `ipc_connection`.
pub fn get_session_overview(ipc_connection: &mut Connection, request_id: u64) -> SessionOverview {
    ipc_connection
        .send(&IpcRequest {
            request_id,
            request_kind: IpcRequestKind::Discovery,
        })
        .expect("send discovery");
    let discovery_response: IpcResponse = ipc_connection.recv().expect("discovery reply");
    let IpcResult::Overview(session_overview) = discovery_response.answer_result else {
        panic!(
            "expected an overview, got {:?}",
            discovery_response.answer_result
        );
    };
    session_overview
}

/// The id of the seeded session's one tab and of its one pane, read from the
/// session's overview over a fresh connection. Panics unless the session
/// holds exactly one tab and one pane.
pub fn get_seeded_tab_and_pane_ids(
    runtime_directory: &Path,
    session_id: SessionId,
) -> (TabId, PaneId) {
    let mut overview_connection = open_session_connection(runtime_directory, session_id);
    let session_overview = get_session_overview(&mut overview_connection, 2);
    let [seeded_tab] = session_overview.tabs.as_slice() else {
        panic!("expected one tab, got {:?}", session_overview.tabs);
    };
    let [seeded_pane] = session_overview.panes.as_slice() else {
        panic!("expected one pane, got {:?}", session_overview.panes);
    };
    (seeded_tab.tab_id, seeded_pane.pane_id)
}

/// How many clients the session reports over `ipc_connection`.
pub fn count_attached_clients(ipc_connection: &mut Connection, request_id: u64) -> usize {
    get_session_overview(ipc_connection, request_id)
        .clients
        .len()
}

/// Ask over `ipc_connection` until the session reports `expected_client_count`
/// clients, numbering the requests from `request_id`. Returns the next unused
/// request id. Panics once [`TEST_WAIT_TIMEOUT_DURATION`] has passed.
pub fn wait_for_client_count(
    ipc_connection: &mut Connection,
    expected_client_count: usize,
    request_id: u64,
) -> u64 {
    let deadline = Instant::now() + TEST_WAIT_TIMEOUT_DURATION;
    let mut request_id = request_id;
    loop {
        let observed_client_count = count_attached_clients(ipc_connection, request_id);
        request_id += 1;
        if observed_client_count == expected_client_count {
            return request_id;
        }
        assert!(
            Instant::now() < deadline,
            "the session reports {observed_client_count} attached clients, not {expected_client_count}",
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Submit a command over `ipc_connection`, as an external `koshi` invocation
/// naming `session_id` and no client, and return the events it emitted.
/// Panics unless the session applied it.
pub fn submit_test_command(
    ipc_connection: &mut Connection,
    session_id: SessionId,
    command: Command,
    request_id: u64,
) -> Vec<Event> {
    submit_test_command_for_client(ipc_connection, session_id, None, command, request_id)
}

/// Submit a command over `ipc_connection` with `Prepare` and `Commit`, as an
/// external `koshi` invocation naming `session_id` and targeting
/// `target_client_id`, and return the session's answer.
pub fn submit_test_command_for_answer(
    ipc_connection: &mut Connection,
    session_id: SessionId,
    target_client_id: Option<ClientId>,
    command: Command,
    request_id: u64,
) -> IpcResult {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_external_cli(Some(session_id), target_client_id),
        command,
    );
    send_committed_request(
        ipc_connection,
        IpcRequest {
            request_id,
            request_kind: IpcRequestKind::SubmitCommand {
                command_envelope: Box::new(command_envelope),
                fired_action: None,
            },
        },
    );
    let command_response: IpcResponse = ipc_connection.recv().expect("command reply");
    command_response.answer_result
}

/// [`submit_test_command_for_answer`], returning the events the command
/// emitted. Panics unless the session applied it.
pub fn submit_test_command_for_client(
    ipc_connection: &mut Connection,
    session_id: SessionId,
    target_client_id: Option<ClientId>,
    command: Command,
    request_id: u64,
) -> Vec<Event> {
    let answer_result = submit_test_command_for_answer(
        ipc_connection,
        session_id,
        target_client_id,
        command,
        request_id,
    );
    let IpcResult::CommandResult(CommandResult::Ok {
        command_id: _,
        emitted_events,
    }) = answer_result
    else {
        panic!("expected the command to apply, got {answer_result:?}");
    };
    emitted_events
}

/// An attached client's connection, and the receiver that applies the painted
/// updates read off it. One receiver reads one connection from its first
/// frame on.
pub struct ViewerConnection {
    /// The connection the client attached on. The session writes the
    /// client's event frames and painted updates to it.
    pub ipc_connection: Connection,
    /// Applies the painted updates read off `ipc_connection`, in order.
    painted_update_receiver: PaintedUpdateReceiver,
}

impl From<Connection> for ViewerConnection {
    fn from(ipc_connection: Connection) -> Self {
        ViewerConnection {
            ipc_connection,
            painted_update_receiver: PaintedUpdateReceiver::new(),
        }
    }
}

/// Read `viewer_connection`'s event stream until `accepts_session_frame`
/// accepts a frame, on a thread this one can give up waiting on. Returns the
/// connection, still open, and every frame read, the accepted one last: each
/// JSON frame, and each painted update once its last part arrived. Each
/// painted update is reported painted on the connection, as a client reports
/// each update it paints. Panics once [`TEST_WAIT_TIMEOUT_DURATION`] has
/// passed with no accepted frame.
///
/// Each JSON frame is decoded as a [`SessionEvent`]. A response frame written
/// on an attached client's connection fails the read: an [`IpcResponse`]
/// encodes as a two-field record, a `SessionEvent` as a one-field one.
pub fn read_session_frames_until(
    viewer_connection: impl Into<ViewerConnection>,
    accepts_session_frame: impl Fn(&SessionFrame<SessionEvent>) -> bool + Send + 'static,
) -> (ViewerConnection, Vec<SessionFrame<SessionEvent>>) {
    read_session_frames_reporting_paints(viewer_connection, accepts_session_frame, true)
}

/// [`read_session_frames_until_painted_frame`] that reports no update
/// painted, as a client does that has not painted yet. The session's writing
/// thread then sends this connection no update after the first one that waits
/// for a report.
pub fn read_session_frames_until_painted_frame_reporting_no_paint(
    viewer_connection: impl Into<ViewerConnection>,
    accepts_painted_frame: impl Fn(&ReceivedPaintedFrame) -> bool + Send + 'static,
) -> (ViewerConnection, Vec<SessionFrame<SessionEvent>>) {
    read_session_frames_reporting_paints(
        viewer_connection,
        move |session_frame| match session_frame {
            SessionFrame::Painted(received_painted_frame) => {
                accepts_painted_frame(received_painted_frame)
            }
            SessionFrame::Event(_)
            | SessionFrame::ImageChunk(_)
            | SessionFrame::ViewerSocket(_) => false,
        },
        false,
    )
}

/// [`read_session_frames_until`], reporting each painted update painted
/// only when `should_report_paints` is `true`.
fn read_session_frames_reporting_paints(
    viewer_connection: impl Into<ViewerConnection>,
    accepts_session_frame: impl Fn(&SessionFrame<SessionEvent>) -> bool + Send + 'static,
    should_report_paints: bool,
) -> (ViewerConnection, Vec<SessionFrame<SessionEvent>>) {
    let mut viewer_connection = viewer_connection.into();
    let (read_result_sender, read_result_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut session_frames = Vec::new();
        loop {
            let received_frame = viewer_connection
                .ipc_connection
                .recv_message_or_binary::<SessionEvent>()
                .expect("an event frame");
            let Some(session_frame) = viewer_connection
                .painted_update_receiver
                .accept_session_frame(received_frame)
                .expect("a painted update part that applies")
            else {
                continue;
            };
            if let (true, SessionFrame::Painted(received_painted_frame)) =
                (should_report_paints, &session_frame)
            {
                let update_sequence = received_painted_frame.update_sequence;
                viewer_connection
                    .ipc_connection
                    .send(&build_paint_report_request(update_sequence))
                    .expect("the paint report is written");
            }
            let is_accepted_session_frame = accepts_session_frame(&session_frame);
            session_frames.push(session_frame);
            if is_accepted_session_frame {
                break;
            }
        }
        let _ = read_result_sender.send((viewer_connection, session_frames));
    });
    read_result_receiver
        .recv_timeout(TEST_WAIT_TIMEOUT_DURATION)
        .expect("the awaited frame reaches the viewer")
}

/// Turn normal mouse tracking with SGR encoding on in `pane_id`, the way the
/// program running there does, and read `viewer_connection`'s stream until
/// a painted frame shows the pane asking for reports. From that frame on, a
/// forwarded event is written to the pane.
pub fn wait_for_mouse_tracking(
    fake_pty_backend: &FakePtyBackend,
    pane_id: PaneId,
    viewer_connection: impl Into<ViewerConnection>,
) -> ViewerConnection {
    fake_pty_backend
        .push_output(pane_id, b"\x1b[?1000h\x1b[?1006h".to_vec())
        .expect("the pane was spawned");
    let (viewer_connection, _) =
        read_session_frames_until_painted_frame(viewer_connection, move |received_painted_frame| {
            received_painted_frame
                .painted_frame
                .pane_snapshots
                .iter()
                .any(|pane_snapshot| {
                    pane_snapshot.pane_id == pane_id
                        && pane_snapshot.mouse_tracking == MouseTracking::Normal
                })
        });
    viewer_connection
}

/// [`read_session_frames_until`] stopping at the first painted update that
/// `accepts_painted_frame` accepts.
pub fn read_session_frames_until_painted_frame(
    viewer_connection: impl Into<ViewerConnection>,
    accepts_painted_frame: impl Fn(&ReceivedPaintedFrame) -> bool + Send + 'static,
) -> (ViewerConnection, Vec<SessionFrame<SessionEvent>>) {
    read_session_frames_until(
        viewer_connection,
        move |session_frame| match session_frame {
            SessionFrame::Painted(received_painted_frame) => {
                accepts_painted_frame(received_painted_frame)
            }
            SessionFrame::Event(_)
            | SessionFrame::ImageChunk(_)
            | SessionFrame::ViewerSocket(_) => false,
        },
    )
}

/// [`read_session_frames_until`] stopping at [`SessionEvent::Detached`].
pub fn read_session_frames_to_detached(
    viewer_connection: impl Into<ViewerConnection>,
) -> (ViewerConnection, Vec<SessionFrame<SessionEvent>>) {
    read_session_frames_until(viewer_connection, |session_frame| {
        *session_frame == SessionFrame::Event(SessionEvent::Detached)
    })
}

/// [`read_session_frames_until`] stopping at the answer to mouse round `request_id`.
pub fn read_session_frames_to_mouse_answer(
    viewer_connection: impl Into<ViewerConnection>,
    request_id: u64,
) -> (ViewerConnection, Vec<SessionFrame<SessionEvent>>) {
    read_session_frames_until(
        viewer_connection,
        move |session_frame| match session_frame {
            SessionFrame::Event(SessionEvent::MouseAnswer {
                request_id: answered_request_id,
                mouse_answers: _,
            }) => *answered_request_id == request_id,
            SessionFrame::Event(_)
            | SessionFrame::Painted(_)
            | SessionFrame::ImageChunk(_)
            | SessionFrame::ViewerSocket(_) => false,
        },
    )
}

/// The painted update `session_frames` ends with. Panics unless the last
/// frame read is a painted update.
pub fn get_last_painted_frame(
    session_frames: &[SessionFrame<SessionEvent>],
) -> &ReceivedPaintedFrame {
    match session_frames.last() {
        Some(SessionFrame::Painted(received_painted_frame)) => received_painted_frame,
        other_session_frame => {
            panic!("expected the run to end with a painted update, got {other_session_frame:?}")
        }
    }
}
