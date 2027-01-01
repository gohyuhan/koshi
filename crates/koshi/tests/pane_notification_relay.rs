//! A program in a real pane prints a desktop notification after it reads a
//! line, and the session relays it to the attached client that typed that
//! line, and to no other client.
//!
//! Each test starts a real `koshi serve-session` process under a fresh test
//! home and attaches two clients over the session socket: the typing client,
//! with the scenario's system notification setting, and the watching client,
//! with system notifications on. The control connection creates a pane for the
//! typing client, which focuses it. The typing client types `x` and Enter,
//! tagged with the count of the first frame that shows the pane as its typed
//! pane. The program prints the notification and exits, and the pane closes.
//! The script runs through `sh -c` on Unix and `cmd.exe /C` on Windows.
//!
//! Each client reads every host write the relay sends it before its
//! `PaneRemoved` for the pane. Each test reads both clients up to that event.

mod common;

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use koshi_core::ids::{ClientId, PaneId, SessionId};
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, NamedKey};
use koshi_ipc::error::IpcError;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::protocol::{
    ClientRequest, GraphicsCapabilities, IpcRequest, IpcRequestKind, IpcResponse, IpcResult,
    ViewerConsent,
};
use koshi_ipc::transport::FrameWriter;
use koshi_runtime::runtime::painted_update::SessionFrame;
use koshi_test_support::fixtures::{
    build_key_input_for_chord, send_attach_answer_received, send_committed_request,
};

use common::session_connection::{
    create_pane, forward_session_frames, wait_for_session_connection, ATTACH_VIEWPORT_SIZE,
};
use common::{
    build_shell_spawn_spec, build_short_test_directory, resolve_runtime_directory_under_home,
    start_session_server_under_home, WAIT_DURATION,
};

/// The pane program: read one line, print the notification, then exit.
#[cfg(unix)]
const PRINT_AFTER_LINE_SCRIPT: &str = "read line; printf '\\033]777;notify;Build;done\\033\\\\'";
/// The pane program on Windows: read one line, echo the notification, then
/// exit.
#[cfg(windows)]
const PRINT_AFTER_LINE_SCRIPT: &str = "set /p _line= & echo \u{1b}]777;notify;Build;done\u{1b}\\";

/// The notification bytes the pane program prints.
const NOTIFICATION_BYTES: &[u8] = b"\x1b]777;notify;Build;done\x1b\\";

/// One client attached over the session socket.
struct AttachedTestClient {
    /// The id the session minted for this client.
    client_id: ClientId,
    /// Every event and applied painted update the client read, in arrival
    /// order, then the read that ended the stream.
    session_frames: Receiver<Result<SessionFrame<SessionEvent>, IpcError>>,
    /// The client's own uplink, shared with the reading thread.
    request_writer: Arc<Mutex<FrameWriter>>,
}

impl AttachedTestClient {
    /// Attach to `session_id` in `runtime_directory` with system notifications
    /// `should_show_system_notifications` and opening on the viewer off.
    ///
    /// # Panics
    /// When the attach is not answered `Attached`.
    fn attach_with_system_notifications(
        runtime_directory: &Path,
        session_id: SessionId,
        should_show_system_notifications: bool,
    ) -> AttachedTestClient {
        let (mut client_connection, _endpoint_file) =
            wait_for_session_connection(runtime_directory, session_id);
        send_committed_request(
            &mut client_connection,
            IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::Attach {
                    viewport_size: ATTACH_VIEWPORT_SIZE,
                    resume_client_id: None,
                    resume_token: None,
                    pane_area: None,
                    can_pan_panes: false,
                    graphics_capabilities: GraphicsCapabilities::default(),
                    cell_size: None,
                    link_timeout_ms: None,
                    max_frames_per_second: 60,
                    placement_preview_target: None,
                    painted_input_view: None,
                    is_viewer_local_input_mode_on: false,
                    viewer_consent: ViewerConsent {
                        can_server_act_on_viewer: false,
                        should_auto_forward_ports: false,
                        can_server_write_clipboard: true,
                        should_show_system_notifications,
                    },
                },
            },
        );
        let attach_response: IpcResponse = client_connection
            .recv()
            .expect("the server answers the attach");
        let IpcResult::Attached { client_id, .. } = attach_response.answer_result else {
            panic!(
                "expected an attach reply, got {:?}",
                attach_response.answer_result
            );
        };
        send_attach_answer_received(&mut client_connection, 3);
        let (session_frame_reader, request_writer) = client_connection.split();
        let request_writer = Arc::new(Mutex::new(request_writer));
        AttachedTestClient {
            client_id,
            session_frames: forward_session_frames(
                session_frame_reader,
                Arc::clone(&request_writer),
            ),
            request_writer,
        }
    }

    /// The `input_pane_moved_by_others_count` of the first painted update
    /// whose client part types into `pane_id`.
    ///
    /// # Panics
    /// When no such update arrives within [`WAIT_DURATION`], or the stream
    /// ends first.
    fn wait_for_typed_pane_frame_count(&self, pane_id: PaneId) -> u64 {
        let read_deadline = Instant::now() + WAIT_DURATION;
        loop {
            let read_timeout = read_deadline.saturating_duration_since(Instant::now());
            match self.session_frames.recv_timeout(read_timeout) {
                Ok(Ok(SessionFrame::Painted(received_painted_frame))) => {
                    let client_snapshot = &received_painted_frame.painted_frame.client_snapshot;
                    if client_snapshot.typed_pane_id == Some(pane_id) {
                        return client_snapshot.input_pane_moved_by_others_count;
                    }
                }
                Ok(Ok(
                    SessionFrame::Event(_)
                    | SessionFrame::ImageChunk(_)
                    | SessionFrame::ViewerSocket(_),
                )) => {}
                Ok(Err(stream_error)) => {
                    panic!(
                        "the event stream ended before a frame typed into the pane: {stream_error}"
                    )
                }
                Err(RecvTimeoutError::Timeout) => {
                    panic!("no frame typed into the pane within {WAIT_DURATION:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("the event stream closed before a frame typed into the pane")
                }
            }
        }
    }

    /// Type `x` and Enter into the client's typed pane, tagged with
    /// `painted_input_pane_moved_by_others_count`.
    ///
    /// # Panics
    /// When the request cannot be written.
    fn type_line(&self, painted_input_pane_moved_by_others_count: u64) {
        self.request_writer
            .lock()
            .expect("the request writer")
            .send(&ClientRequest {
                request_id: 4,
                typed_at: MachineUptime::read(),
                request_kind: IpcRequestKind::Keyboard {
                    key_inputs: vec![
                        build_key_input_for_chord(KeyChord::from_parts(
                            BindingModifierFlags::NONE,
                            Key::Char('x'),
                        )),
                        build_key_input_for_chord(KeyChord::from_parts(
                            BindingModifierFlags::NONE,
                            Key::Named(NamedKey::Enter),
                        )),
                    ],
                    painted_input_pane_moved_by_others_count,
                },
            })
            .expect("the typed line is written");
    }

    /// The bytes of every host write the client reads before its
    /// `PaneRemoved` for `pane_id`, in arrival order.
    ///
    /// # Panics
    /// When that event does not arrive within [`WAIT_DURATION`], or the
    /// stream ends first.
    fn read_host_writes_until_pane_removed(&self, pane_id: PaneId) -> Vec<Vec<u8>> {
        let mut host_write_bytes: Vec<Vec<u8>> = Vec::new();
        let read_deadline = Instant::now() + WAIT_DURATION;
        loop {
            let read_timeout = read_deadline.saturating_duration_since(Instant::now());
            match self.session_frames.recv_timeout(read_timeout) {
                Ok(Ok(SessionFrame::Event(SessionEvent::HostWrite {
                    host_write_bytes: received_bytes,
                }))) => host_write_bytes.push(received_bytes),
                Ok(Ok(SessionFrame::Event(SessionEvent::PaneRemoved {
                    pane_id: removed_pane_id,
                }))) if removed_pane_id == pane_id => return host_write_bytes,
                Ok(Ok(_)) => {}
                Ok(Err(stream_error)) => {
                    panic!("the event stream ended before the pane closed: {stream_error}")
                }
                Err(RecvTimeoutError::Timeout) => {
                    panic!("the pane did not close within {WAIT_DURATION:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("the event stream closed before the pane closed")
                }
            }
        }
    }
}

/// The host writes each client read before the pane closed.
struct ScenarioOutcome {
    /// The host write bytes the typing client read, in arrival order.
    typing_client_host_writes: Vec<Vec<u8>>,
    /// The host write bytes the watching client read, in arrival order.
    watching_client_host_writes: Vec<Vec<u8>>,
}

/// Attach the typing client with system notifications
/// `should_show_system_notifications` and the watching client with system
/// notifications on, have the typing client type one line into a new pane
/// running [`PRINT_AFTER_LINE_SCRIPT`], and read both clients until the pane
/// closes.
fn run_notification_scenario(should_show_system_notifications: bool) -> ScenarioOutcome {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    let session_id = SessionId::new();
    let mut session_process =
        start_session_server_under_home(test_home_directory.path(), &runtime_directory, session_id);

    let typing_client = AttachedTestClient::attach_with_system_notifications(
        &runtime_directory,
        session_id,
        should_show_system_notifications,
    );
    let watching_client =
        AttachedTestClient::attach_with_system_notifications(&runtime_directory, session_id, true);

    let (mut control_connection, _control_endpoint_file) =
        wait_for_session_connection(&runtime_directory, session_id);
    let pane_id = create_pane(
        &mut control_connection,
        session_id,
        typing_client.client_id,
        Some(build_shell_spawn_spec(PRINT_AFTER_LINE_SCRIPT)),
    );
    drop(control_connection);

    let painted_input_pane_moved_by_others_count =
        typing_client.wait_for_typed_pane_frame_count(pane_id);
    typing_client.type_line(painted_input_pane_moved_by_others_count);

    let outcome = ScenarioOutcome {
        typing_client_host_writes: typing_client.read_host_writes_until_pane_removed(pane_id),
        watching_client_host_writes: watching_client.read_host_writes_until_pane_removed(pane_id),
    };
    drop(typing_client);
    drop(watching_client);
    session_process.terminate_session_server();
    outcome
}

#[test]
fn a_pane_notification_reaches_only_the_terminal_that_typed_with_system_notifications_on() {
    let outcome = run_notification_scenario(true);

    assert_eq!(
        outcome.typing_client_host_writes,
        vec![NOTIFICATION_BYTES.to_vec()]
    );
    assert_eq!(outcome.watching_client_host_writes, Vec::<Vec<u8>>::new());
}

#[test]
fn a_pane_notification_reaches_no_terminal_when_the_typist_has_system_notifications_off() {
    let outcome = run_notification_scenario(false);

    assert_eq!(outcome.typing_client_host_writes, Vec::<Vec<u8>>::new());
    assert_eq!(outcome.watching_client_host_writes, Vec::<Vec<u8>>::new());
}
