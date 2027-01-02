//! Tests for the attached client: which session a bare `koshi join` settles
//! on from a listing, that joining by id asks the router nothing, how one frame
//! read from the event stream decides whether the loop keeps reading and, when
//! it does not, how it ended, and the mouse path — what the pile folds to, what
//! one round writes, that a write never waits for an answer or for the socket,
//! and what an answer applies when it does come back. It also covers what a
//! paste sends, what it ends, what a paste too big for one frame costs, the
//! picker that chooses how long the loop may sleep, and what one frame draws:
//! the mode it moves the viewer to, the hint bar it lists that mode's bindings
//! in, and what a pass must move before the loop draws again on its own. It
//! also covers coming back after the session replaces its own process image:
//! that the join names the client record this terminal holds, and every way
//! back that fails reporting the death a broken connection already reports, and
//! a first dial that a session refuses for the token it advertised before,
//! which joins once the session advertises its own. It also covers the stretch
//! with no link: the redial countdown and its pauses, what a restart holds and
//! sends after the join, what a redial drops, that the quit keybinding leaves
//! at once with a link and without one, that a lock key switches the mode the
//! next key resolves in before the session answers, with a link and during a
//! restart, a restarted session that never answers the join, and what a viewer
//! that stopped dialing or left while reconnecting prints and exits with. It
//! also covers how a typed value reads as a session id or as a display name,
//! and that a termination signal puts a quit on the loop's channel and is
//! recorded unless this process ignores it. These tests also check that an
//! accepted Enter swap updates the shown pane rectangles without a resize,
//! that placement messages describe both panes inside the preview, and that a
//! pointer moving along a top border draws again only when the shown or marked
//! handle changes.

use crate::viewer_opener::ViewerOpenAttempt;
use koshi_renderer::pane_buttons::PaneButton;
use koshi_renderer::{ChromeButton, ChromeButtonHover};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Size as RatatuiSize};

use koshi_config::layer::{PartialKeybindingsConfig, PartialKoshiConfig};
use koshi_config::types::{
    KeybindingsConfig, LocalEchoMode, ModeBindings, ModeName, ToastPosition,
};
use koshi_core::action::ClientActionKind;
use koshi_core::attention::{AttentionReasonKind, HeldPane};
use koshi_core::client::ClientOrigin;
use koshi_core::command::{
    ClearSelectionArgs, CliExitCode, CloseTabArgs, FocusTabArgs, GridPosition, NewTabArgs,
    PanePlacementAnchor, QuitArgs, Selection, SelectionKind, SetSelectionArgs, TabTarget,
    TiledPlacementTarget, VisualCommand,
};
use koshi_core::constant::{DEFAULT_MAX_FRAMES_PER_SECOND, MIN_LINK_TIMEOUT_MS};
use koshi_core::event::{HeldCommandRejection, LastPanePlacement, RejectReason};
use koshi_core::geometry::{Direction, PaneArea, Point, Rect, SplitDirection};
use koshi_core::ids::{ClientId, PaneId, TabId};
use koshi_core::key::{
    BindingModifierFlags, Key, KeyChord, KeyEventKind, KeyIdentity, KeyInput, KeyModifierFlags,
    NamedKey, TEXT_ONLY_KEY_CODEPOINT,
};
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseAnswer, MouseButton, MouseKind, MouseTracking, ScrollDirection};
use koshi_core::notification::{
    NotificationQueue, NotificationQueueOwner, NotificationSeverity, NotificationSubject,
};
use koshi_input::host::{Event, Parser};
use koshi_input::keyboard::decode_key_event;
use koshi_ipc::endpoint::{compute_socket_address, EndpointFile};
use koshi_ipc::frame::{
    FrameClient, FrameFloatingPane, FrameFloatingPaneSlot, FrameGraphicsProtocol, FrameImageAction,
    FrameImageDisplay, FrameImageRecordHeader, FrameImageTransfer, FrameLayoutArea, FrameSession,
    FrameSlot, FrameTab, PaintedFrame,
};
use koshi_ipc::protocol::{
    ClipboardReadRefusal, ConnectionToken, FiredAction, IpcErrorCode, IpcErrorPayload, IpcResponse,
    IpcResult, PaintedInputView, ProcessImageId, ViewerOpenOptions, ViewerOpenRefusal,
    ViewerOpenTarget,
};
use koshi_ipc::remote_servers::{resolve_server_store_path, ServerStore};
use koshi_ipc::remote_wire::{RemoteClientFrame, RemoteServerFrame};
use koshi_ipc::router::{
    compute_router_socket_address, resolve_router_endpoint_path, RouterRequest, RouterResponse,
    ROUTER_PROTOCOL_VERSION,
};
use koshi_ipc::transport::{
    build_frame_halves, Connection, Deadlined, Listener, MAX_FRAME_BYTE_COUNT,
};
use koshi_layout::mode::LayoutMode;
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_pty::backend::state::PtyBackend;
use koshi_renderer::snapshot::{
    ClientSnapshot, CommittedRegions, CursorSnapshot, FloatingPane, FloatingPaneMoveDraft,
    FloatingPaneSlot, FloatingPaneTray, GridView, ImagePlacementSnapshot, LayoutAreaSnapshot,
    MousePane, NotificationCenter, NotificationToast, PaneSlot, PaneSnapshot, PeerSnapshot,
    PlacementHandleHover, PlacementSnapshot, PlacementSource, PlacementTabSnapshot, RenderSnapshot,
    ScrollbackMetadata, SessionSnapshot, TabMetadata, TabSnapshot,
};
use koshi_renderer::{
    build_frame_geometry_with_client_chip_groups, find_tooltip_hover, resolve_hit_region,
    solve_painted_client_chip_groups, ClientChipHover, ClientChipHoverTarget, HitRegion,
    TooltipHover,
};
use koshi_terminal::graphics::{
    DecodedImage, GraphicsProtocol, ImageAction, ImageDisplay, ImageRecord,
};
use koshi_terminal::grid::state::Grid;
use koshi_terminal::style::Style;

use koshi_test_support::fixtures::{build_floating_pane_id, build_test_uuid_with_suffix};

use super::*;
use crate::attach::clipboard_read_request::tests::refuse_every_host_read;
use crate::attach::paint::build_render_snapshot;
use crate::floating_pane_tray::tests::{build_client_with_open_tray, build_tray_mouse_frame};
use crate::input::tests::{build_client_viewing, build_keymap_for_modes};
use crate::mouse::tests::{
    build_mouse_frame_on_tab_of, build_mouse_motion, build_one_pane_mouse_frame,
    build_plain_mouse_pane, build_render_snapshot_from_mouse_frame, get_content_cell,
    handle_mouse_and_update_pointer_hover,
};
use crate::tests::{
    build_core_bound_action, build_core_fired_action, build_input_read_stamp,
    build_one_pane_floating_pane_slot, build_test_client, create_session_with_attached_client,
    float_placement_source_pane, get_source_tab_snapshot_mut, NO_ROOM_TAB_SIZE, TEST_VIEWPORT_SIZE,
};
use crate::{
    FloatingPaneMoveSelection, PaneMoveMode, PlacementMode, PlacementModeLifetime,
    PlacementTargetOutcome,
};
use koshi_core::clipboard::ClipboardTargets;
use koshi_core::ids::FloatingPaneId;
use koshi_runtime::runtime::painted_update::{PaintedUpdateSender, ReceivedPaintedFrame};
use koshi_runtime::runtime::pty_inbox::InboxSink;
use koshi_runtime::server::Server;
use koshi_test_support::fake_pty::FakePtyBackend;
use koshi_test_support::fixtures::{
    build_accepted_hello_result, build_fixed_epoch_notification_queue, build_image_chunk_frame,
    build_restarting_refusal, build_test_runtime_directory, connect_test_socket_pair,
    spawn_session_listening_before_it_advertises, spawn_session_replacing_its_image,
    write_router_endpoint_file, write_session_endpoint_file,
};

impl<B: Backend> Screen<B> {
    /// A screen over `backend` that has drawn nothing yet, with no native
    /// image output and no cell measurement.
    pub(super) fn from_backend_and_viewport_size(backend: B, viewport_size: Size) -> Self {
        Self::from_backend_with_graphics_support(
            backend,
            viewport_size,
            terminal::GraphicsSupport::Unsupported,
            None,
        )
    }

    /// A screen over `backend` that has drawn nothing yet, with
    /// `graphics_support` and `cell_size`. Its paint driver starts at
    /// `viewport_size`, and the frame bytes the backend does not write go
    /// nowhere.
    fn from_backend_with_graphics_support(
        backend: B,
        viewport_size: Size,
        graphics_support: terminal::GraphicsSupport,
        cell_size: Option<PixelCellSize>,
    ) -> Self {
        Self::with_graphics_support(
            terminal::PaintDriver::from_backend(backend, viewport_size),
            terminal::TerminalOutput::from_terminal_sink(Box::new(io::sink())),
            viewport_size,
            graphics_support,
            cell_size,
            Arc::new(|| {}),
        )
    }

    /// Build the render snapshot `painted_frame` carries and draw it with
    /// [`Screen::draw_snapshot`].
    fn draw_painted_frame(
        &mut self,
        client: &mut Client,
        painted_frame: Box<PaintedFrame>,
    ) -> Option<MouseFrame> {
        self.draw_painted_frame_with_placement_preview(client, painted_frame, None)
    }

    /// [`Self::draw_painted_frame`] of a frame that carries
    /// `placement_preview`.
    fn draw_painted_frame_with_placement_preview(
        &mut self,
        client: &mut Client,
        painted_frame: Box<PaintedFrame>,
        placement_preview: Option<Arc<PlacementPreview>>,
    ) -> Option<MouseFrame> {
        let mut render_snapshot =
            build_render_snapshot(&build_received_painted_frame(*painted_frame));
        render_snapshot.placement_preview = placement_preview;
        self.draw_snapshot(client, render_snapshot)
    }

    /// [`Screen::compute_next_image_wakeup_at`] at the current instant.
    fn compute_next_image_wakeup(&self) -> Option<Duration> {
        self.compute_next_image_wakeup_at(Instant::now())
    }
}

/// [`report_terminal_size_with_cell_size`] with no cell measurement in hand.
fn report_terminal_size(client: &mut Client, uplink: &mut Uplink) {
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    report_terminal_size_with_cell_size(client, uplink, &mut cell_size_query, None);
}

/// [`handle_terminal_input_event`] with a fresh terminal query state, no
/// painted frame and no held mouse actions, for `runtime_event` read at
/// `read_at` against the frame `client` painted last, an event that does not
/// fire the quit binding.
fn process_runtime_input(
    client: &mut Client,
    uplink: &mut Uplink,
    runtime_event: RuntimeEvent,
    read_at: Instant,
) {
    process_runtime_input_over_frame(client, uplink, None, runtime_event, read_at);
}

/// [`process_runtime_input`] with `mouse_frame` as the frame this terminal
/// painted last.
fn process_runtime_input_over_frame(
    client: &mut Client,
    uplink: &mut Uplink,
    mouse_frame: Option<&MouseFrame>,
    runtime_event: RuntimeEvent,
    read_at: Instant,
) {
    let read_stamp = InputReadStamp {
        read_at,
        painted_input_pane_moved_by_others_count: client
            .get_input_read_clock()
            .get_painted_input_pane_moved_by_others_count(),
    };
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    assert_eq!(
        handle_terminal_input_event(
            client,
            uplink,
            &mut cell_size_query,
            mouse_frame,
            None,
            TerminalInput {
                runtime_events: vec![runtime_event],
                read_stamp,
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );
}

/// `runtime_event` on the attachment loop's channel, read from this terminal
/// at `read_at`.
pub(super) fn build_input_incoming(runtime_event: RuntimeEvent, read_at: Instant) -> Incoming {
    Incoming::Input(Box::new(TerminalInput {
        runtime_events: vec![runtime_event],
        read_stamp: build_input_read_stamp(read_at),
    }))
}

/// The smallest frame a session can paint: one empty tab, no panes, the client
/// unlocked.
pub(super) fn build_test_painted_frame() -> PaintedFrame {
    build_test_painted_frame_with_lock_mode(LockMode::Normal)
}

/// A normal painted frame carrying `viewport_size` in both its client and active-tab
/// data.
fn build_test_painted_frame_with_viewport_size(viewport_size: Size) -> PaintedFrame {
    let mut painted_frame = build_test_painted_frame();
    painted_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = viewport_size;
    painted_frame.client_snapshot.viewport_size = viewport_size;
    painted_frame
}

/// The same frame, reporting the client in `lock_mode`. Each call mints a new
/// session id and a new tab id.
fn build_test_painted_frame_with_lock_mode(lock_mode: LockMode) -> PaintedFrame {
    let active_tab_id = TabId::new();
    PaintedFrame {
        session_snapshot: FrameSession {
            session_id: SessionId::new(),
            session_name: String::from("session"),
            active_tab_snapshot: FrameTab {
                tab_id: active_tab_id,
                tab_name: String::from("tab"),
                layout_area: FrameLayoutArea {
                    solved_size: Size {
                        column_count: 80,
                        row_count: 24,
                    },
                    pane_slots: Vec::new(),
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
                last_pane_placement: None,
            },
            tab_snapshots: Vec::new(),
            floating_pane_slots: Vec::new(),
            floating_panes: Vec::new(),
            peers: Vec::new(),
            waiting_pane_count: 0,
        },
        pane_snapshots: Vec::new(),
        client_snapshot: FrameClient {
            client_id: ClientId::new(),
            color_index: 0,
            label: String::new(),
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            active_tab_id,
            focused_pane_id: None,
            active_tab_focused_pane_id: None,
            lock_mode,
            last_settled_lock_command_id: None,
            last_applied_floating_pane_move_command_id: None,
            last_applied_placement_command_id: None,
            is_mouse_selection_enabled: false,
            typed_pane_id: None,
            input_pane_moved_by_others_count: 0,
            dropped_input_request_count: 0,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        },
    }
}

/// The applied first painted update of a connection whose JSON part is
/// `painted_frame`, a frame that holds no pane.
///
/// # Panics
/// Panics when `painted_frame` holds a pane.
fn build_received_painted_frame(painted_frame: PaintedFrame) -> ReceivedPaintedFrame {
    assert_eq!(
        painted_frame.pane_snapshots.len(),
        0,
        "a pane's rows travel in the update beside the frame"
    );
    ReceivedPaintedFrame {
        update_sequence: 1,
        painted_frame: Arc::new(painted_frame),
        placement_preview: None,
        pane_views: Vec::new(),
    }
}

/// The applied first painted update of a connection whose JSON part is
/// `painted_frame`, a frame that holds no pane, and whose placement preview is
/// `placement_preview`.
fn build_received_painted_frame_with_placement_preview(
    painted_frame: PaintedFrame,
    placement_preview: PlacementPreview,
) -> ReceivedPaintedFrame {
    let mut render_snapshot =
        build_render_snapshot(&build_received_painted_frame(painted_frame.clone()));
    render_snapshot.placement_preview = Some(Arc::new(placement_preview));
    crate::attach::paint::tests::carry_first_painted_frame(&render_snapshot, &painted_frame)
}

/// One listing row for a session displayed as `session_name`, on this machine.
fn build_test_session_row(session_name: &str) -> SessionRow {
    SessionRow {
        session_id: SessionId::new(),
        session_name: String::from(session_name),
        server_name_or_address: None,
        owner_user_id: None,
        started_by: None,
    }
}

#[test]
fn no_running_session_leaves_nothing_to_attach_to() {
    let selection_error =
        parse_session_selection(0, "").expect_err("an empty listing has no session");
    assert_eq!(selection_error.to_string(), "no koshi session is running");
    assert_eq!(
        CliExitCode::from(&selection_error),
        CliExitCode::SessionNotFound
    );
}

#[test]
fn one_row_settles_without_reading_a_line() {
    let session_rows = [build_test_session_row("solo")];
    assert_eq!(
        select_session_index(&session_rows).expect("one row needs no picking"),
        0
    );
}

#[test]
fn only_a_single_local_row_settles_without_asking() {
    // (total rows, how many are local) → whether the picker skips the prompt.
    assert!(
        is_single_local_session_selection(1, 1),
        "one local session, nothing remote"
    );
    assert!(
        !is_single_local_session_selection(1, 0),
        "one remote session still asks"
    );
    assert!(
        !is_single_local_session_selection(2, 2),
        "two local sessions ask"
    );
    assert!(
        !is_single_local_session_selection(2, 1),
        "one local beside one remote asks"
    );
    assert!(
        !is_single_local_session_selection(3, 0),
        "remote-only listings ask"
    );
}

#[test]
fn a_single_row_still_needs_its_number_typed_when_picking() {
    // `select_session` sends a lone remote row through `parse_session_selection`:
    // an empty line refuses instead of settling on the row.
    let session_rows = [build_test_session_row("solo")];
    parse_session_selection(session_rows.len(), "").expect_err("an empty line names no row");
    assert_eq!(
        parse_session_selection(session_rows.len(), "1").expect("1 is in range"),
        0
    );
}

#[test]
fn the_typed_number_picks_that_row() {
    let session_rows = [
        build_test_session_row("a"),
        build_test_session_row("b"),
        build_test_session_row("c"),
    ];
    assert_eq!(
        parse_session_selection(session_rows.len(), "2").expect("2 is in range"),
        1
    );
    assert_eq!(
        parse_session_selection(session_rows.len(), "2\n")
            .expect("the read line keeps its newline"),
        1
    );
}

#[test]
fn two_rows_carrying_one_session_id_are_told_apart_by_their_place() {
    // Two rows, one session id: the answer is the place, not the id.
    let shared_session_id = SessionId::new();
    let session_rows = [
        SessionRow {
            session_id: shared_session_id,
            session_name: String::from("web"),
            server_name_or_address: Some(String::from("desk")),
            owner_user_id: None,
            started_by: None,
        },
        SessionRow {
            session_id: shared_session_id,
            session_name: String::from("web"),
            server_name_or_address: Some(String::from("desk-ip")),
            owner_user_id: None,
            started_by: None,
        },
    ];

    assert_eq!(
        parse_session_selection(session_rows.len(), "1").expect("1 is in range"),
        0
    );
    assert_eq!(
        parse_session_selection(session_rows.len(), "2").expect("2 is in range"),
        1,
        "the second row is reachable even though it shares the first row's id"
    );
}

#[test]
fn a_line_that_is_not_a_listed_number_is_refused() {
    let session_rows = [
        build_test_session_row("a"),
        build_test_session_row("b"),
        build_test_session_row("c"),
    ];
    for typed_input in ["0", "4", "x"] {
        let selection_error = parse_session_selection(session_rows.len(), typed_input)
            .expect_err("the line names no listed row");
        assert_eq!(
            selection_error.to_string(),
            format!(
                "invalid arguments: `{typed_input}` is not one of the listed sessions. Expected a number 1 to 3."
            )
        );
        assert_eq!(
            CliExitCode::from(&selection_error),
            CliExitCode::UsageOrConfig
        );
    }
}

/// A stand-in router that records the name of every request it is asked. It
/// answers a Hello with the settled protocol version and refuses every other
/// request with `BadToken`.
///
/// It serves one connection and records each request before it answers it. A
/// caller that has its answer finds its request already in the returned list.
fn build_recording_router(runtime_directory: &Path) -> Arc<Mutex<Vec<&'static str>>> {
    serve_stand_in_router(runtime_directory, |_| {
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::BadToken,
            message: String::from("the stand-in router refuses every request after the Hello"),
        })
    })
}

/// A stand-in router that records the name of every request it is asked. It
/// answers a Hello with the settled protocol version and every other request
/// with what `answer_request` gives for it.
///
/// It serves one connection and records each request before it answers it. A
/// caller that has its answer finds its request already in the returned list.
pub(super) fn serve_stand_in_router(
    runtime_directory: &Path,
    answer_request: impl Fn(&RouterRequestKind) -> RouterResult + Send + 'static,
) -> Arc<Mutex<Vec<&'static str>>> {
    let socket_address = compute_router_socket_address(runtime_directory);
    let listener = Listener::bind(&socket_address).expect("bind the stand-in router");
    EndpointFile {
        socket_address,
        connection_token: ConnectionToken::generate(),
        process_id: std::process::id(),
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("write the router endpoint file");

    let request_kind_names = Arc::new(Mutex::new(Vec::new()));
    let recorded_request_kind_names = Arc::clone(&request_kind_names);
    thread::spawn(move || {
        let Ok(mut connection) = listener.accept() else {
            return;
        };
        while let Ok(request) = connection.recv::<RouterRequest>() {
            recorded_request_kind_names
                .lock()
                .expect("the list outlives every panic")
                .push(request.request_kind.get_request_kind_name());
            let router_result = match request.request_kind {
                RouterRequestKind::Hello { .. } => RouterResult::Hello {
                    protocol_version: ROUTER_PROTOCOL_VERSION,
                    build_version: String::new(),
                    process_image_id: Some(ProcessImageId::get_own()),
                },
                other_request_kind => answer_request(&other_request_kind),
            };
            let _ = connection.send(&RouterResponse {
                request_id: Some(request.request_id),
                answer_result: router_result,
            });
        }
    });
    request_kind_names
}

#[test]
fn attaching_by_id_skips_the_selector_lookup() {
    let runtime_directory = build_test_runtime_directory();
    let recorded_request_kind_names = build_recording_router(runtime_directory.path());
    let session_id = SessionId::new();

    let attach_error = attach_session(
        runtime_directory.path(),
        None,
        session_id,
        LoadedAppConfig::default(),
    )
    .expect_err("no endpoint file advertises that session");

    let request_kind_names = recorded_request_kind_names
        .lock()
        .expect("the list outlives every panic")
        .clone();
    assert_eq!(
        request_kind_names
            .iter()
            .filter(|request_kind_name| **request_kind_name == "AttachLookup")
            .count(),
        0,
        "the router was asked {request_kind_names:?}"
    );
    let CliError::SessionNotFound { session_name } = attach_error else {
        panic!("expected SessionNotFound, got {attach_error:?}");
    };
    assert_eq!(session_name, session_id.to_string());
}

/// A lookup by display name dials the router: the stand-in answers the Hello,
/// records both requests, and its refusal of the lookup comes back as the
/// error.
#[test]
fn looking_up_a_name_asks_the_selector_lookup() {
    let runtime_directory = build_test_runtime_directory();
    let recorded_request_kind_names = build_recording_router(runtime_directory.path());

    let lookup_error = lookup_session_address(runtime_directory.path(), "quiet-lake")
        .expect_err("the stand-in router refuses the lookup");

    let request_kind_names = recorded_request_kind_names
        .lock()
        .expect("the list outlives every panic")
        .clone();
    assert_eq!(request_kind_names, vec!["Hello", "AttachLookup"]);
    let CliError::IpcUnavailable { detail } = lookup_error else {
        panic!("expected IpcUnavailable, got {lookup_error:?}");
    };
    assert_eq!(
        detail,
        "the stand-in router refuses every request after the Hello"
    );
}

#[test]
fn the_detached_frame_ends_the_stream_cleanly() {
    assert_eq!(
        classify_session_event(&Ok(SessionEvent::Detached)),
        Some(AttachmentEnding::Detached)
    );
}

#[test]
fn the_quit_frame_ends_the_stream_with_the_session() {
    assert_eq!(
        classify_session_event(&Ok(SessionEvent::Quit)),
        Some(AttachmentEnding::SessionEnded)
    );
}
#[test]
fn a_closed_socket_ends_the_stream_as_a_death() {
    assert_eq!(
        classify_session_event(&Err(IpcError::Disconnected)),
        Some(AttachmentEnding::ConnectionDied)
    );
}

#[test]
fn a_frame_that_does_not_decode_ends_the_stream_as_a_death() {
    let session_error = Err(IpcError::MalformedFrame {
        error_detail: "expected value".to_string(),
    });
    assert_eq!(
        classify_session_event(&session_error),
        Some(AttachmentEnding::ConnectionDied)
    );
}

#[test]
fn a_transport_failure_ends_the_stream_as_a_death() {
    let session_error = Err(IpcError::Transport {
        error_detail: "connection reset".to_string(),
    });
    assert_eq!(
        classify_session_event(&session_error),
        Some(AttachmentEnding::ConnectionDied)
    );
}

#[test]
fn every_other_frame_keeps_the_stream_reading() {
    let mut notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(SessionId::new()));
    let posted_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Info,
            "saved",
            None,
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    let session_events = [
        SessionEvent::ImageContentReleased {
            image_content_ids: vec![7],
        },
        SessionEvent::NotificationPosted {
            revision: 1,
            posted_entry,
        },
        SessionEvent::HostWrite {
            host_write_bytes: b"\x07".to_vec(),
        },
        SessionEvent::ClipboardCopyPart {
            copied_bytes: b"a".to_vec(),
        },
        SessionEvent::ClipboardCopyRequested {
            pane_id: PaneId::new(),
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"b".to_vec(),
            copy_request_id: None,
        },
        SessionEvent::CommandRejected {
            command_id: CommandId::new(),
            fired_action: None,
            reject_reason: RejectReason::TargetGone,
            help: None,
        },
        SessionEvent::PaneAttentionCleared {
            pane_id: PaneId::new(),
            tab_id: None,
            client_id: None,
        },
        SessionEvent::PaneRemoved {
            pane_id: PaneId::new(),
        },
        SessionEvent::Pong,
        SessionEvent::Resync {
            held_panes: Vec::new(),
            dropped_event_count: 3,
            notification_queue: build_fixed_epoch_notification_queue(
                NotificationQueueOwner::Session(SessionId::new()),
            ),
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        },
    ];
    for session_event in session_events {
        assert_eq!(
            classify_session_event(&Ok(session_event.clone())),
            None,
            "{session_event:?}"
        );
    }
}

#[test]
fn a_mouse_answer_keeps_the_stream_reading() {
    let session_event = SessionEvent::MouseAnswer {
        request_id: 7,
        mouse_answers: vec![MouseAnswer::Resized {
            pane_id: PaneId::new(),
            border_side: Direction::Up,
            resize_step: -1,
            applied_cell_count: 3,
        }],
    };
    assert_eq!(classify_session_event(&Ok(session_event)), None);
}

/// A handle of the saved server at `server_address`, in a data directory that
/// does not exist: every lookup finds no saved server.
pub(crate) fn build_test_server_handle(server_address: &str) -> SavedServerHandle {
    SavedServerHandle::from_store_directory(
        PathBuf::from("/koshi-test-missing-data-directory"),
        ServerAddresses::from_single_address(server_address.to_string()),
        None,
    )
}

/// A claim on a new client id with the resume token [`PREVIOUS_RESUME_TOKEN`].
fn build_test_rejoin_claim() -> RejoinClaim {
    RejoinClaim {
        client_id: ClientId::new(),
        resume_token: ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN),
    }
}

/// A session on this machine, which is the home every report test below uses
/// unless it names the remote one.
pub(super) fn build_local_home() -> Home {
    Home::Local {
        runtime_directory: PathBuf::from("/tmp/koshi-test"),
        owner_user_id: None,
    }
}

/// A session on another machine, reached through the saved server at
/// `laptop.local:7654`.
pub(super) fn build_remote_home() -> Home {
    Home::Remote {
        saved_server_handle: build_test_server_handle("laptop.local:7654"),
    }
}

/// The home of a terminal attached to a saved server, and the data directory
/// that holds the saved-server store.
pub(super) struct TestRemoteHome {
    pub(super) home: Home,
    _data_directory: tempfile::TempDir,
}

/// The home of a server at `remote_addresses` whose certificate fingerprint is
/// `ab` 32 times. The store holds one server called `server_name` at those
/// addresses, whose fingerprint is `saved_fingerprint_part` 32 times.
pub(super) fn build_saved_remote_home(
    server_name: Option<&str>,
    remote_addresses: &[&str],
    saved_fingerprint_part: &str,
) -> TestRemoteHome {
    let data_directory = tempfile::tempdir().expect("create the data directory");
    let saved_server = SavedServer {
        certificate_fingerprint: Some(saved_fingerprint_part.repeat(32)),
        ..build_test_saved_server(server_name, remote_addresses)
    };
    let server_addresses = saved_server.server_addresses.clone();
    ServerStore {
        saved_servers: vec![saved_server],
        ..ServerStore::new()
    }
    .write_server_store_to_path(&resolve_server_store_path(data_directory.path()))
    .expect("the saved servers are written");
    TestRemoteHome {
        home: Home::Remote {
            saved_server_handle: SavedServerHandle::from_store_directory(
                data_directory.path().to_path_buf(),
                server_addresses,
                Some("ab".repeat(32)),
            ),
        },
        _data_directory: data_directory,
    }
}

/// The record of a server called `server_name` at `remote_addresses`, with no
/// certificate fingerprint.
pub(super) fn build_test_saved_server(
    server_name: Option<&str>,
    remote_addresses: &[&str],
) -> SavedServer {
    SavedServer {
        server_name: server_name.map(str::to_string),
        server_addresses: ServerAddresses::try_from(
            remote_addresses
                .iter()
                .map(|remote_address| (*remote_address).to_string())
                .collect::<Vec<String>>(),
        )
        .expect("the addresses are allowed"),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: None,
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    }
}

#[test]
fn a_death_reports_the_cause_and_how_to_reattach() {
    let session_id = SessionId::new();
    let ending_error = report_attachment_ending(
        &build_local_home(),
        AttachmentEnding::ConnectionDied,
        session_id,
        None,
    )
    .expect_err("a death is an error");
    assert_eq!(
        ending_error.to_string(),
        format!(
            "The session ended unexpectedly.\n  Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join {session_id}`."
        )
    );
    assert_eq!(CliExitCode::from(&ending_error), CliExitCode::RuntimeAction);
}

#[test]
fn two_lost_links_are_equal_only_when_their_causes_print_the_same_text() {
    let build_lost_link = |detail: &str| {
        AttachmentEnding::LinkLost(Box::new(CliError::Runtime {
            detail: detail.to_string(),
        }))
    };

    assert_eq!(
        build_lost_link("connection refused"),
        build_lost_link("connection refused")
    );
    assert_ne!(
        build_lost_link("connection refused"),
        build_lost_link("connection timed out")
    );
    assert_ne!(
        build_lost_link("connection refused"),
        AttachmentEnding::ConnectionDied
    );
    assert_ne!(
        AttachmentEnding::ConnectionDied,
        build_lost_link("connection refused")
    );
}

#[test]
fn two_refusals_after_a_restart_are_equal_only_when_their_refusals_print_the_same_text() {
    let build_refusal_after_restart = |detail: &str| {
        AttachmentEnding::RefusedAfterRestart(Box::new(CliError::IpcUnavailable {
            detail: detail.to_string(),
        }))
    };

    assert_eq!(
        build_refusal_after_restart("this session holds no such client"),
        build_refusal_after_restart("this session holds no such client")
    );
    assert_ne!(
        build_refusal_after_restart("this session holds no such client"),
        build_refusal_after_restart("this session speaks protocol version 9")
    );
    assert_ne!(
        build_refusal_after_restart("this session holds no such client"),
        AttachmentEnding::Restarting
    );
    assert_ne!(
        build_refusal_after_restart("this session holds no such client"),
        AttachmentEnding::LinkLost(Box::new(CliError::IpcUnavailable {
            detail: "this session holds no such client".to_string(),
        }))
    );
}

#[test]
fn a_link_answering_in_the_format_of_koshi_0_4_0_is_a_refused_dial() {
    let dial_error = build_link_failure(IpcError::PreviousReleaseAnswer);

    let DialError::Refused(CliError::PreviousReleaseServer { detail }) = dial_error else {
        panic!("expected a refused dial, got {dial_error:?}");
    };
    assert_eq!(
        detail,
        "the server answered in the format of koshi 0.4.0 or older, which this koshi cannot \
         talk to"
    );
}

#[test]
fn a_link_that_breaks_is_an_unreachable_dial() {
    let dial_error = build_link_failure(IpcError::Disconnected);

    let DialError::Unreachable(CliError::IpcUnavailable { detail }) = dial_error else {
        panic!("expected an unreachable dial, got {dial_error:?}");
    };
    assert_eq!(detail, "ipc peer disconnected");
}

#[test]
fn a_refused_redial_ends_the_stretch_with_no_link_with_that_refusal() {
    let redial_answer = build_redial_answer(
        Err(DialError::Refused(CliError::Runtime {
            detail: "the server host:7654 did not admit the connection".to_string(),
        })),
        ClientId::new(),
        Some(&ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN)),
    );

    let RejoinAnswer::Ended(attachment_ending) = redial_answer else {
        panic!("a refused dial ends the redial");
    };
    assert_eq!(
        attachment_ending,
        AttachmentEnding::LinkLost(Box::new(CliError::Runtime {
            detail: "the server host:7654 did not admit the connection".to_string(),
        }))
    );
}

#[test]
fn an_unreachable_or_restarting_server_answers_a_redial_as_unreachable() {
    let unreachable_answer = build_redial_answer(
        Err(DialError::Unreachable(CliError::IpcUnavailable {
            detail: "connection refused".to_string(),
        })),
        ClientId::new(),
        None,
    );
    let restarting_answer = build_redial_answer(
        Err(DialError::Restarting(CliError::IpcUnavailable {
            detail: "the router is restarting".to_string(),
        })),
        ClientId::new(),
        None,
    );

    let RejoinAnswer::Unreachable(CliError::IpcUnavailable {
        detail: unreachable_detail,
    }) = unreachable_answer
    else {
        panic!("an unreachable server is dialed again");
    };
    assert_eq!(unreachable_detail, "connection refused");
    let RejoinAnswer::Unreachable(CliError::IpcUnavailable {
        detail: restarting_detail,
    }) = restarting_answer
    else {
        panic!("a restarting server is dialed again");
    };
    assert_eq!(restarting_detail, "the router is restarting");
}

#[test]
fn a_restarted_remote_session_that_refuses_this_protocol_version_ends_the_redial_at_once_with_that_refusal(
) {
    let rejoin_claim = build_test_rejoin_claim();
    let mut dial_count = 0_u32;
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_count += 1;
            Err(DialError::Refused(CliError::ProtocolVersionRefused {
                detail: "this session speaks protocol version 9".to_string(),
            }))
        },
        Instant::now() + RESTART_WINDOW_DURATION,
        rejoin_claim.client_id,
        Some(&rejoin_claim.resume_token),
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RemoteRefusedThisBuild {
            refusal: Box::new(CliError::ProtocolVersionRefused {
                detail: "this session speaks protocol version 9".to_string(),
            }),
            rejoin_claim: Some(rejoin_claim),
        })
    );
    assert_eq!(dial_count, 1);
}

#[test]
fn a_restarted_remote_session_that_refuses_for_another_reason_is_dialed_again() {
    let mut dial_count = 0_u32;
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_count += 1;
            if dial_count == 1 {
                return Err(DialError::Refused(CliError::IpcUnavailable {
                    detail: "session 7 is running but did not answer: it is restarting".to_string(),
                }));
            }
            Err(DialError::Refused(CliError::OutdatedKoshi {
                detail: "the koshi on host:7654 runs a newer release".to_string(),
            }))
        },
        Instant::now() + RESTART_WINDOW_DURATION,
        ClientId::new(),
        None,
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RemoteRefusedThisBuild {
            refusal: Box::new(CliError::OutdatedKoshi {
                detail: "the koshi on host:7654 runs a newer release".to_string(),
            }),
            rejoin_claim: None,
        })
    );
    assert_eq!(dial_count, 2);
}

#[test]
fn a_restarted_remote_session_of_an_older_server_is_dialed_at_a_doubling_pause() {
    let joined_client_id = ClientId::new();
    let redial_start = Instant::now();
    let mut dial_instants: Vec<Instant> = Vec::new();
    let mut kept_connections = Vec::new();
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_instants.push(Instant::now());
            if dial_instants.len() < 4 {
                return Err(DialError::Refused(CliError::OutdatedServer {
                    detail: "the koshi on host:7654 runs an older release".to_string(),
                }));
            }
            let (joined_session, connection) = build_joined_session(joined_client_id);
            kept_connections.push(connection);
            Ok(joined_session)
        },
        Instant::now() + RESTART_WINDOW_DURATION,
        ClientId::new(),
        None,
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Ok(joined_client_id)
    );
    // Each dial comes at least its pause after the one before: 250 ms, 500 ms,
    // 1 s, then 2 s.
    let pauses: Vec<Duration> = std::iter::once(redial_start)
        .chain(dial_instants.iter().copied())
        .zip(dial_instants.iter().copied())
        .map(|(earlier_instant, dial_instant)| dial_instant - earlier_instant)
        .collect();
    assert_eq!(pauses.len(), 4);
    for (pause, shortest_pause_ms) in pauses.iter().zip([250, 500, 1000, 2000]) {
        assert!(
            *pause >= Duration::from_millis(shortest_pause_ms),
            "{pauses:?}"
        );
    }
}

#[test]
fn a_restarted_remote_session_that_does_not_admit_the_secret_is_dialed_once() {
    let mut dial_count = 0_u32;
    let build_access_refusal = || CliError::AccessRefused {
        detail: "the server host:7654 did not admit the connection".to_string(),
    };
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_count += 1;
            Err(DialError::Refused(build_access_refusal()))
        },
        Instant::now() + RESTART_WINDOW_DURATION,
        ClientId::new(),
        None,
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RefusedAfterRestart(Box::new(
            build_access_refusal()
        )))
    );
    assert_eq!(dial_count, 1);
}

#[test]
fn a_restarted_remote_session_still_refusing_past_the_deadline_ends_with_that_refusal() {
    let mut dial_count = 0_u32;
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_count += 1;
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: "session 7 is running but did not answer: it is restarting".to_string(),
            }))
        },
        Instant::now(),
        ClientId::new(),
        None,
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RefusedAfterRestart(Box::new(
            CliError::IpcUnavailable {
                detail: "session 7 is running but did not answer: it is restarting".to_string(),
            }
        )))
    );
    assert_eq!(dial_count, 1);
}

#[test]
fn a_restarted_remote_session_refused_first_and_unreachable_past_the_deadline_ends_as_restarting() {
    let restart_deadline = Instant::now() + Duration::from_secs(2);
    let mut dial_count = 0_u32;
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_count += 1;
            if dial_count == 1 {
                return Err(DialError::Refused(CliError::IpcUnavailable {
                    detail: "session 7 is running but did not answer: it is restarting".to_string(),
                }));
            }
            thread::sleep(restart_deadline.saturating_duration_since(Instant::now()));
            Err(DialError::Unreachable(CliError::IpcUnavailable {
                detail: "connection refused".to_string(),
            }))
        },
        restart_deadline,
        ClientId::new(),
        None,
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::Restarting)
    );
    assert_eq!(dial_count, 2);
}

#[test]
fn a_restarted_remote_session_still_unreachable_past_the_deadline_ends_the_redial() {
    let mut dial_count = 0_u32;
    let redial_result = redial_restarted_remote_session_with(
        || {
            dial_count += 1;
            Err(DialError::Unreachable(CliError::IpcUnavailable {
                detail: "connection refused".to_string(),
            }))
        },
        Instant::now(),
        ClientId::new(),
        None,
    );

    assert_eq!(
        redial_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::Restarting)
    );
    assert_eq!(dial_count, 1);
}

#[test]
fn a_detach_and_a_session_end_both_succeed() {
    let session_id = SessionId::new();
    assert_eq!(
        report_attachment_ending(
            &build_local_home(),
            AttachmentEnding::Detached,
            session_id,
            None
        )
        .expect("a detach is a success"),
        ()
    );
    assert_eq!(
        report_attachment_ending(
            &build_local_home(),
            AttachmentEnding::SessionEnded,
            session_id,
            None,
        )
        .expect("a session ending is a success"),
        ()
    );
}
#[test]
fn the_restarting_frame_ends_the_stream_to_come_back_on_the_new_socket() {
    assert_eq!(
        classify_session_event(&Ok(SessionEvent::Restarting)),
        Some(AttachmentEnding::Restarting)
    );
}

/// The attach settings of a terminal that shows no images, at the default
/// frame rate.
pub(super) const TEXT_ONLY_ATTACH_SETTINGS: AttachSettings = AttachSettings {
    graphics_support: terminal::GraphicsSupport::Unsupported,
    max_frames_per_second: DEFAULT_MAX_FRAMES_PER_SECOND,
};

/// The token a test's client attached under, which the wait watches for a
/// change.
pub(super) const OLD_CONNECTION_TOKEN: &str = "the token this client attached under";

/// The token the image replacing the session mints when it binds again.
const NEW_CONNECTION_TOKEN: &str = "the token the new image minted";

/// The resume token the attach before the restart minted, which the return
/// after the restart presents.
const PREVIOUS_RESUME_TOKEN: &str = "the resume token the last attach minted";

/// The resume token a stand-in restarted session mints for the attach it
/// answers.
const MINTED_RESUME_TOKEN: &str = "the resume token the rejoin minted";

/// The one pane every Attach result of [`build_attached_result`] lists: a
/// fixed pane that waits for a person.
fn build_attached_held_pane() -> HeldPane {
    HeldPane {
        pane_id: PaneId::from_uuid(build_test_uuid_with_suffix(1)),
        is_waiting: true,
    }
}

/// The Attach result naming `client_id` and `session_id`, echoing `pane_area`
/// and minting `resume_token`, with the empty notification queue
/// [`build_fixed_epoch_notification_queue`] gives and the held pane
/// [`build_attached_held_pane`] gives.
pub(super) fn build_attached_result(
    client_id: ClientId,
    session_id: SessionId,
    pane_area: Option<PaneArea>,
    resume_token: Option<ConnectionToken>,
) -> IpcResult {
    IpcResult::Attached {
        client_id,
        session_id,
        notification_queue: build_fixed_epoch_notification_queue(NotificationQueueOwner::Session(
            session_id,
        )),
        held_panes: vec![build_attached_held_pane()],
        resume_token,
        pane_area,
        client_origin: ClientOrigin::Local { is_same_user: true },
        session_os_family: OsFamily::Windows,
        last_taken_request_id: None,
        session_uptime: None,
    }
}

/// A stand-in session that has just come back from replacing its own process
/// image: it binds `session_id`'s socket, advertises it under [`NEW_CONNECTION_TOKEN`],
/// and serves one connection.
///
/// `protocol_version_refusal_message` is the sentence it refuses the Hello with as
/// [`IpcErrorCode::UnsupportedVersion`], and `None` accepts the Hello.
/// A `Prepare` carrying an Attach is answered `Prepared`, and the Attach is
/// recorded in the returned slot. `attach_answer` is how it answers the
/// `Commit` that runs the Attach: `Ok` is the client id it hands back, with the
/// resume token [`MINTED_RESUME_TOKEN`], and `Err` is the sentence it refuses
/// with. A caller holding that answer finds its Attach already in the returned
/// slot.
pub(super) fn spawn_restarted_session(
    runtime_directory: &Path,
    session_id: SessionId,
    protocol_version_refusal_message: Option<&'static str>,
    attach_answer: Result<ClientId, &'static str>,
) -> Arc<Mutex<Option<IpcRequestKind>>> {
    let socket_address = compute_socket_address(runtime_directory, session_id);
    let listener = Listener::bind(&socket_address).expect("bind the stand-in session");
    write_session_endpoint_file(
        runtime_directory,
        session_id,
        NEW_CONNECTION_TOKEN,
        std::process::id(),
    );

    let recorded_request_kind = Arc::new(Mutex::new(None));
    let request_kind_slot = Arc::clone(&recorded_request_kind);
    thread::spawn(move || {
        let Ok(mut connection) = listener.accept() else {
            return;
        };
        while let Ok(request) = connection.recv::<IpcRequest>() {
            let ipc_result = match &request.request_kind {
                IpcRequestKind::Hello { .. } => match protocol_version_refusal_message {
                    Some(refusal_message) => IpcResult::Error(IpcErrorPayload {
                        code: IpcErrorCode::UnsupportedVersion,
                        message: String::from(refusal_message),
                    }),
                    None => build_accepted_hello_result(),
                },
                IpcRequestKind::Prepare(prepared_kind)
                    if matches!(**prepared_kind, IpcRequestKind::Attach { .. }) =>
                {
                    *request_kind_slot
                        .lock()
                        .expect("the slot outlives every panic") = Some((**prepared_kind).clone());
                    IpcResult::Prepared
                }
                IpcRequestKind::Commit => match attach_answer {
                    Ok(client_id) => build_attached_result(
                        client_id,
                        session_id,
                        None,
                        Some(ConnectionToken::from_secret(MINTED_RESUME_TOKEN)),
                    ),
                    Err(message) => IpcResult::Error(IpcErrorPayload {
                        code: IpcErrorCode::BadToken,
                        message: String::from(message),
                    }),
                },
                _ => IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::UnsupportedKind,
                    message: String::from("the stand-in session serves only a join"),
                }),
            };
            let _ = connection.send(&IpcResponse {
                request_id: Some(request.request_id),
                answer_result: ipc_result,
            });
        }
    });
    recorded_request_kind
}

/// The token the image after the next one mints, once the new image replaces
/// itself again.
const THIRD_CONNECTION_TOKEN: &str = "the token the image after it minted";

#[test]
fn an_attach_commit_answered_with_another_reply_kind_leaves_the_attach_unanswered() {
    let attach_error = parse_attached_session(IpcResult::Restarting)
        .expect_err("a Restarting does not answer an attach");

    let CliError::CommittedRequestUnanswered { detail } = attach_error else {
        panic!("expected CommittedRequestUnanswered, got {attach_error:?}");
    };
    assert_eq!(
        detail,
        "the session answered with an unexpected Restarting reply"
    );
}

#[test]
fn an_attach_commit_refused_while_restarting_is_session_restarting() {
    let attach_error =
        parse_attached_session(build_restarting_refusal()).expect_err("a refusal does not join");

    let CliError::SessionRestarting { detail } = attach_error else {
        panic!("expected SessionRestarting, got {attach_error:?}");
    };
    assert_eq!(detail, "The session is restarting. Ask again in a moment.");
}

#[test]
fn coming_back_to_a_session_that_restarts_again_waits_for_its_next_image_and_joins_it() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let session_thread = spawn_session_replacing_its_image(
        runtime_directory.path(),
        session_id,
        NEW_CONNECTION_TOKEN,
        THIRD_CONNECTION_TOKEN,
        |_| build_restarting_refusal(),
        move |request_kind| {
            let IpcRequestKind::Attach { .. } = request_kind else {
                panic!("expected an Attach, got {request_kind:?}");
            };
            build_attached_result(client_id, session_id, None, None)
        },
    );

    let joined_session = rejoin_session(
        runtime_directory.path(),
        session_id,
        client_id,
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    )
    .expect("the next image hands the client record back");

    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(joined_session.attach_answer.session_id, session_id);
    assert_eq!(
        joined_session.connection_token,
        ConnectionToken::from_secret(THIRD_CONNECTION_TOKEN)
    );
    drop(joined_session);
    session_thread.join().expect("the stand-in session exits");
}

#[test]
fn an_attach_answer_is_taken_whether_or_not_it_echoes_a_pane_area() {
    let client_id = ClientId::new();
    let session_id = SessionId::new();

    let echoed_attached_session = parse_attached_session(build_attached_result(
        client_id,
        session_id,
        Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 22,
        })),
        None,
    ))
    .expect("the answer of a session that echoes the field is accepted");
    let silent_attached_session =
        parse_attached_session(build_attached_result(client_id, session_id, None, None))
            .expect("the answer of an older session is accepted too");

    let expected_attach_answer = SessionAttachAnswer {
        client_id,
        session_id,
        resume_token: None,
        notification_queue: build_fixed_epoch_notification_queue(NotificationQueueOwner::Session(
            session_id,
        )),
        held_panes: vec![build_attached_held_pane()],
        client_origin: ClientOrigin::Local { is_same_user: true },
        session_os_family: OsFamily::Windows,
        last_taken_request_id: None,
        session_uptime: None,
    };
    assert_eq!(echoed_attached_session, expected_attach_answer);
    assert_eq!(silent_attached_session, expected_attach_answer);
}

/// A stream half over bytes held in memory: reads come from `read_bytes`,
/// writes land in `written_bytes`, and each read and each write records the
/// deadline and the idle timeout the half held when it started.
struct RecordedLinkHalf {
    /// The bytes the reads return, in order.
    read_bytes: io::Cursor<Vec<u8>>,
    /// Every byte written, in order.
    written_bytes: Arc<Mutex<Vec<u8>>>,
    /// The deadline the last [`Deadlined::set_deadline`] gave and the idle
    /// timeout the last [`Deadlined::set_idle_timeout`] gave.
    link_limits: LinkLimits,
    /// The limits the half held when each read or write started, in order.
    link_limits_at_steps: Arc<Mutex<Vec<LinkLimits>>>,
    /// A write whose bytes hold these bytes fails with `BrokenPipe` and
    /// writes nothing. `None` fails no write.
    refused_write_marker: Option<&'static [u8]>,
}

/// The deadline and the idle timeout a [`RecordedLinkHalf`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LinkLimits {
    /// When every read or write must be finished by, or `None` for no limit.
    deadline: Option<Instant>,
    /// The longest one read or write waits for a byte, or `None` for no limit.
    idle_timeout: Option<Duration>,
}

/// A [`RecordedLinkHalf`] whose reads return `read_bytes`, with no deadline,
/// no idle timeout, nothing written, no step recorded and no write refused.
fn build_recorded_link_half(read_bytes: Vec<u8>) -> RecordedLinkHalf {
    RecordedLinkHalf {
        read_bytes: io::Cursor::new(read_bytes),
        written_bytes: Arc::new(Mutex::new(Vec::new())),
        link_limits: LinkLimits {
            deadline: None,
            idle_timeout: None,
        },
        link_limits_at_steps: Arc::new(Mutex::new(Vec::new())),
        refused_write_marker: None,
    }
}

impl io::Read for RecordedLinkHalf {
    fn read(&mut self, read_buffer: &mut [u8]) -> io::Result<usize> {
        self.link_limits_at_steps
            .lock()
            .expect("the record outlives every panic")
            .push(self.link_limits);
        io::Read::read(&mut self.read_bytes, read_buffer)
    }
}

impl io::Write for RecordedLinkHalf {
    fn write(&mut self, frame_bytes: &[u8]) -> io::Result<usize> {
        self.link_limits_at_steps
            .lock()
            .expect("the record outlives every panic")
            .push(self.link_limits);
        if let Some(refused_write_marker) = self.refused_write_marker {
            if frame_bytes
                .windows(refused_write_marker.len())
                .any(|frame_window| frame_window == refused_write_marker)
            {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
        }
        self.written_bytes
            .lock()
            .expect("the record outlives every panic")
            .extend_from_slice(frame_bytes);
        Ok(frame_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Deadlined for RecordedLinkHalf {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.link_limits.deadline = deadline;
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.link_limits.idle_timeout = idle_timeout;
    }
}

/// The frames a serving machine sends to join a client to `session_id` as
/// `client_id`, as bytes: its `Bridged` carrying the ticket `ticket`, the
/// session's answer to the Hello, its `Prepared`
/// answer to the `Prepare`, numbered 2, its answer to the `Commit`, numbered 3,
/// then the string `after the join`.
fn encode_remote_join_answers(client_id: ClientId, session_id: SessionId) -> Vec<u8> {
    let encoding_half = build_recorded_link_half(Vec::new());
    let encoded_bytes = Arc::clone(&encoding_half.written_bytes);
    let (_, mut frame_writer) = build_frame_halves(
        Box::new(build_recorded_link_half(Vec::new())),
        Box::new(encoding_half),
    );
    frame_writer
        .send(&RemoteServerFrame::Bridged {
            transfer_ticket: Some(ConnectionToken::from_secret("ticket")),
        })
        .expect("the Bridged frame is encoded");
    frame_writer
        .send(&IpcResponse {
            request_id: Some(1),
            answer_result: build_accepted_hello_result(),
        })
        .expect("the Hello answer is encoded");
    frame_writer
        .send(&IpcResponse {
            request_id: Some(2),
            answer_result: IpcResult::Prepared,
        })
        .expect("the Prepare answer is encoded");
    frame_writer
        .send(&IpcResponse {
            request_id: Some(3),
            answer_result: build_attached_result(client_id, session_id, None, None),
        })
        .expect("the Commit answer is encoded");
    frame_writer
        .send(&"after the join")
        .expect("the frame after the join is encoded");
    let remote_join_answer_bytes = encoded_bytes
        .lock()
        .expect("the record outlives every panic")
        .clone();
    remote_join_answer_bytes
}

/// Asserts that `link_limits_at_steps` holds at least one step, that every
/// step held `expected_link_limits`, and then clears the record.
#[track_caller]
fn assert_every_step_held_and_clear(
    link_limits_at_steps: &Mutex<Vec<LinkLimits>>,
    expected_link_limits: LinkLimits,
) {
    let mut link_limits_at_steps = link_limits_at_steps
        .lock()
        .expect("the record outlives every panic");
    assert!(!link_limits_at_steps.is_empty());
    assert_eq!(
        *link_limits_at_steps,
        vec![expected_link_limits; link_limits_at_steps.len()]
    );
    link_limits_at_steps.clear();
}

/// Asserts that `link_limits_at_steps` holds at least one step holding
/// `prepare_link_limits`, then at least one step, each holding one deadline
/// inside `commit_deadline_range` and no idle timeout, and nothing else. Then
/// clears the record.
#[track_caller]
fn assert_prepare_then_commit_steps_and_clear(
    link_limits_at_steps: &Mutex<Vec<LinkLimits>>,
    prepare_link_limits: LinkLimits,
    commit_deadline_range: std::ops::RangeInclusive<Instant>,
) {
    let mut link_limits_at_steps = link_limits_at_steps
        .lock()
        .expect("the record outlives every panic");
    let prepare_step_count = link_limits_at_steps
        .iter()
        .take_while(|link_limits| **link_limits == prepare_link_limits)
        .count();
    assert!(prepare_step_count > 0);
    let commit_link_limits = *link_limits_at_steps
        .get(prepare_step_count)
        .expect("a step runs after the Prepare is answered");
    assert_eq!(commit_link_limits.idle_timeout, None);
    let commit_deadline = commit_link_limits
        .deadline
        .expect("the Commit runs under a deadline");
    assert!(
        commit_deadline_range.contains(&commit_deadline),
        "the Commit deadline {commit_deadline:?} is outside {commit_deadline_range:?}"
    );
    let commit_step_count = link_limits_at_steps.len() - prepare_step_count;
    assert_eq!(
        link_limits_at_steps[prepare_step_count..],
        vec![commit_link_limits; commit_step_count]
    );
    link_limits_at_steps.clear();
}

#[test]
fn a_remote_join_whose_answer_receipt_cannot_be_written_leaves_its_attach_unanswered() {
    let client_id = ClientId::new();
    let session_id = SessionId::new();
    let link_reader_half =
        build_recorded_link_half(encode_remote_join_answers(client_id, session_id));
    let mut link_writer_half = build_recorded_link_half(Vec::new());
    link_writer_half.refused_write_marker = Some(b"AttachAnswerReceived");
    let written_bytes = Arc::clone(&link_writer_half.written_bytes);
    let (frame_reader, frame_writer) =
        build_frame_halves(Box::new(link_reader_half), Box::new(link_writer_half));

    let join_result = join_remote_session(
        remote_client::RemoteLink {
            frame_reader,
            frame_writer,
            server_address: "host:7654".to_string(),
            local_address: TEST_LOCAL_ADDRESS,
            access_term: None,
        },
        "desk",
        ConnectionToken::generate(),
        &SessionSelector::SessionId(session_id),
        None,
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        MIN_LINK_TIMEOUT_MS,
        &AtomicBool::new(false),
        None,
    );

    let Err(DialError::Unreachable(CliError::CommittedRequestUnanswered { detail })) = join_result
    else {
        panic!("expected a committed attach left unanswered");
    };
    assert_eq!(detail, IpcError::Disconnected.render_sanitized_message());
    let written_text = String::from_utf8_lossy(
        &written_bytes
            .lock()
            .expect("the record outlives every panic"),
    )
    .into_owned();
    assert!(
        written_text.contains("\"Commit\"") && !written_text.contains("AttachAnswerReceived"),
        "the Commit went out and the answer receipt did not: {written_text}"
    );
}

#[test]
fn a_remote_join_that_a_newer_dial_overtook_commits_nothing() {
    let session_id = SessionId::new();
    let link_reader_half =
        build_recorded_link_half(encode_remote_join_answers(ClientId::new(), session_id));
    let link_writer_half = build_recorded_link_half(Vec::new());
    let written_bytes = Arc::clone(&link_writer_half.written_bytes);
    let (frame_reader, frame_writer) =
        build_frame_halves(Box::new(link_reader_half), Box::new(link_writer_half));

    let join_result = join_remote_session(
        remote_client::RemoteLink {
            frame_reader,
            frame_writer,
            server_address: "host:7654".to_string(),
            local_address: TEST_LOCAL_ADDRESS,
            access_term: None,
        },
        "desk",
        ConnectionToken::generate(),
        &SessionSelector::SessionId(session_id),
        None,
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        MIN_LINK_TIMEOUT_MS,
        &AtomicBool::new(true),
        None,
    );

    let Err(DialError::Unreachable(CliError::Runtime { detail })) = join_result else {
        panic!("expected a join that ended before its Commit");
    };
    assert_eq!(detail, "a newer dial took the place of this one");
    let written_text = String::from_utf8_lossy(
        &written_bytes
            .lock()
            .expect("the record outlives every panic"),
    )
    .into_owned();
    assert!(
        written_text.contains("\"Prepare\"") && !written_text.contains("\"Commit\""),
        "the Prepare went out and the Commit did not: {written_text}"
    );
}

#[test]
fn a_local_join_says_it_read_the_attached_answer_right_after_it() {
    let (client_connection, serving_connection) = connect_test_socket_pair();
    let (mut client_frame_reader, mut client_frame_writer) = client_connection.split();
    let (mut serving_frame_reader, mut serving_frame_writer) = serving_connection.split();
    serving_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let client_id = ClientId::new();
    let session_id = SessionId::new();
    let join_thread = thread::spawn(move || {
        join_session(
            &mut client_frame_reader,
            &mut client_frame_writer,
            &ConnectionToken::generate(),
            None,
            None,
            TEXT_ONLY_ATTACH_SETTINGS,
            None,
            None,
            None,
            false,
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
            None,
            None,
        )
        .map(|attach_answer| attach_answer.client_id)
    });

    let opening_request_ids: Vec<u64> = (0..2)
        .map(|_| {
            serving_frame_reader
                .recv::<IpcRequest>()
                .expect("the Hello and the Prepare arrive")
                .request_id
        })
        .collect();
    for opening_answer in [
        IpcResponse {
            request_id: Some(1),
            answer_result: build_accepted_hello_result(),
        },
        IpcResponse {
            request_id: Some(2),
            answer_result: IpcResult::Prepared,
        },
    ] {
        serving_frame_writer
            .send(&opening_answer)
            .expect("the opening answer is written");
    }
    let commit_request: IpcRequest = serving_frame_reader.recv().expect("the Commit arrives");
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(3),
            answer_result: build_attached_result(client_id, session_id, None, None),
        })
        .expect("the Commit answer is written");
    let answer_receipt: IpcRequest = serving_frame_reader
        .recv()
        .expect("the answer receipt arrives");

    assert_eq!(opening_request_ids, vec![1, 2]);
    assert_eq!(
        commit_request,
        IpcRequest {
            request_id: 3,
            request_kind: IpcRequestKind::Commit,
        }
    );
    assert_eq!(
        answer_receipt,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::AttachAnswerReceived,
        }
    );
    assert_eq!(
        join_thread
            .join()
            .expect("the join thread ends")
            .expect("the session joins"),
        client_id
    );
}

#[test]
fn a_remote_join_prepares_under_the_link_deadline_commits_under_a_fresh_join_timeout_then_keeps_only_the_idle_timeout(
) {
    let client_id = ClientId::new();
    let session_id = SessionId::new();
    let link_reader_half =
        build_recorded_link_half(encode_remote_join_answers(client_id, session_id));
    let read_link_limits = Arc::clone(&link_reader_half.link_limits_at_steps);
    let link_writer_half = build_recorded_link_half(Vec::new());
    let write_link_limits = Arc::clone(&link_writer_half.link_limits_at_steps);
    let (mut frame_reader, mut frame_writer) =
        build_frame_halves(Box::new(link_reader_half), Box::new(link_writer_half));
    let link_deadline = Instant::now() + remote_client::JOIN_TIMEOUT_DURATION * 2;
    frame_reader.set_deadline(Some(link_deadline));
    frame_writer.set_deadline(Some(link_deadline));
    let connection_token = ConnectionToken::generate();
    let join_started_at = Instant::now();

    let joined_session = join_remote_session(
        remote_client::RemoteLink {
            frame_reader,
            frame_writer,
            server_address: "host:7654".to_string(),
            local_address: TEST_LOCAL_ADDRESS,
            access_term: None,
        },
        "desk",
        connection_token.clone(),
        &SessionSelector::SessionId(session_id),
        None,
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        MIN_LINK_TIMEOUT_MS,
        &AtomicBool::new(false),
        None,
    )
    .expect("the session joins");
    let join_ended_at = Instant::now();

    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(joined_session.attach_answer.session_id, session_id);
    assert_eq!(joined_session.connection_token, connection_token);
    assert_eq!(
        joined_session.transfer_ticket,
        Some(ConnectionToken::from_secret("ticket"))
    );
    assert_eq!(joined_session.attach_answer.resume_token, None);
    let prepare_link_limits = LinkLimits {
        deadline: Some(link_deadline),
        idle_timeout: None,
    };
    let commit_deadline_range = (join_started_at + remote_client::JOIN_TIMEOUT_DURATION)
        ..=(join_ended_at + remote_client::JOIN_TIMEOUT_DURATION);
    assert_prepare_then_commit_steps_and_clear(
        &read_link_limits,
        prepare_link_limits,
        commit_deadline_range.clone(),
    );
    assert_prepare_then_commit_steps_and_clear(
        &write_link_limits,
        prepare_link_limits,
        commit_deadline_range,
    );
    let JoinedSession {
        mut reader,
        mut writer,
        ..
    } = joined_session;

    writer
        .send(&"from the client")
        .expect("the frame is written");
    let received_text: String = reader.recv().expect("the frame after the join is read");

    assert_eq!(received_text, "after the join");
    let joined_link_limits = LinkLimits {
        deadline: None,
        idle_timeout: Some(Duration::from_millis(u64::from(MIN_LINK_TIMEOUT_MS))),
    };
    assert_every_step_held_and_clear(&read_link_limits, joined_link_limits);
    assert_every_step_held_and_clear(&write_link_limits, joined_link_limits);
}

#[test]
fn a_remote_server_block_matches_its_saved_server_by_name_or_unnamed_address() {
    let desk_block = RemoteServerConfig {
        server_reference: "desk".to_string(),
        can_server_act_on_viewer: Some(true),
        should_auto_forward_ports: false,
        can_server_write_clipboard: true,
        session_folder_idle_minutes: 10,
        share_sockets: Vec::new(),
        allowed_forward_targets: Vec::new(),
    };
    let address_block = RemoteServerConfig {
        server_reference: "laptop.local:7654".to_string(),
        can_server_act_on_viewer: Some(true),
        should_auto_forward_ports: false,
        can_server_write_clipboard: true,
        session_folder_idle_minutes: 10,
        share_sockets: Vec::new(),
        allowed_forward_targets: Vec::new(),
    };
    let remote_servers = vec![desk_block.clone(), address_block.clone()];

    for (server_name, expected_block) in [
        (Some("desk"), Some(&desk_block)),
        (Some(" desk "), Some(&desk_block)),
        (None, Some(&address_block)),
        (Some("  "), Some(&address_block)),
        (Some("lab"), None),
    ] {
        let saved_server =
            build_test_saved_server(server_name, &["192.0.2.20:7654", "laptop.local:7654"]);
        assert_eq!(
            find_remote_server_config(&remote_servers, &saved_server),
            expected_block,
            "the server named {server_name:?}"
        );
    }
}

#[test]
fn a_server_goes_into_koshi_kdl_under_its_block_s_name_its_saved_name_or_its_first_address() {
    let laptop_block = RemoteServerConfig::default_for_reference("laptop.local:7654");
    for (remote_server_config, server_name, expected_server_reference) in [
        (Some(&laptop_block), Some("desk"), "laptop.local:7654"),
        (None, Some("desk"), "desk"),
        (None, Some(" desk "), "desk"),
        (None, Some("  "), "192.0.2.20:7654"),
        (None, None, "192.0.2.20:7654"),
    ] {
        let saved_server =
            build_test_saved_server(server_name, &["192.0.2.20:7654", "laptop.local:7654"]);
        assert_eq!(
            resolve_config_server_reference(remote_server_config, &saved_server),
            expected_server_reference,
            "the server named {server_name:?}"
        );
    }
}

#[test]
fn only_an_allowing_block_lets_the_server_act_and_forward_its_ports() {
    let build_block = |can_server_act_on_viewer, should_auto_forward_ports| {
        Some(RemoteServerConfig {
            can_server_act_on_viewer,
            should_auto_forward_ports,
            can_server_write_clipboard: true,
            ..RemoteServerConfig::default_for_reference("desk")
        })
    };
    for (remote_server_config, expected_can_act, expected_should_forward) in [
        (None, false, false),
        (build_block(None, false), false, false),
        (build_block(None, true), false, false),
        (build_block(Some(false), false), false, false),
        (build_block(Some(false), true), false, false),
        (build_block(Some(true), false), true, false),
        (build_block(Some(true), true), true, true),
    ] {
        for should_show_system_notifications in [false, true] {
            assert_eq!(
                build_viewer_consent(
                    remote_server_config.as_ref(),
                    should_show_system_notifications
                ),
                ViewerConsent {
                    can_server_act_on_viewer: expected_can_act,
                    should_auto_forward_ports: expected_should_forward,
                    can_server_write_clipboard: true,
                    should_show_system_notifications,
                },
                "{remote_server_config:?}"
            );
        }
    }
}

#[test]
fn a_server_writes_this_clipboard_until_its_block_says_no_or_the_store_gives_no_server() {
    let saved_server = build_test_saved_server(Some("desk"), &["192.0.2.20:7654"]);
    let remote_home = Home::Remote {
        saved_server_handle: build_test_server_handle("192.0.2.20:7654"),
    };
    let build_config = |can_server_write_clipboard| ClientConfig {
        remote_servers: vec![RemoteServerConfig {
            can_server_write_clipboard,
            ..RemoteServerConfig::default_for_reference("desk")
        }],
        ..ClientConfig::default()
    };
    for (saved_server, client_config, expected_can_write) in [
        (Some(&saved_server), ClientConfig::default(), true),
        (Some(&saved_server), build_config(true), true),
        (Some(&saved_server), build_config(false), false),
        (None, build_config(true), false),
    ] {
        assert_eq!(
            build_home_viewer_consent(&remote_home, saved_server, &client_config),
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: expected_can_write,
                should_show_system_notifications: client_config
                    .notifications
                    .should_show_system_notifications,
            },
            "{saved_server:?} with {:?}",
            client_config.remote_servers
        );
    }
}

#[test]
fn a_remote_join_carries_the_viewer_consent_it_is_given_in_its_attach() {
    for viewer_consent in [
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    ] {
        let (client_connection, serving_connection) = connect_test_socket_pair();
        let (client_frame_reader, client_frame_writer) = client_connection.split();
        let (mut serving_frame_reader, mut serving_frame_writer) = serving_connection.split();
        serving_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
        let client_id = ClientId::new();
        let session_id = SessionId::new();
        let (join_result_sender, join_result_receiver) = mpsc::channel();
        thread::spawn(move || {
            let join_result = join_remote_session(
                remote_client::RemoteLink {
                    frame_reader: client_frame_reader,
                    frame_writer: client_frame_writer,
                    server_address: "host:7654".to_string(),
                    local_address: TEST_LOCAL_ADDRESS,
                    access_term: None,
                },
                "desk",
                ConnectionToken::generate(),
                &SessionSelector::SessionId(session_id),
                None,
                None,
                TEXT_ONLY_ATTACH_SETTINGS,
                None,
                None,
                None,
                false,
                viewer_consent,
                MIN_LINK_TIMEOUT_MS,
                &AtomicBool::new(false),
                None,
            );
            let _ = join_result_sender.send(join_result.map(|joined_session| {
                (
                    joined_session.attach_answer.client_id,
                    joined_session.attach_answer.session_id,
                )
            }));
        });

        let _remote_attach: RemoteClientFrame = serving_frame_reader
            .recv()
            .expect("the serving machine's Attach arrives");
        serving_frame_writer
            .send(&RemoteServerFrame::Bridged {
                transfer_ticket: None,
            })
            .expect("the Bridged frame is written");
        serving_frame_writer
            .send(&IpcResponse {
                request_id: Some(1),
                answer_result: build_accepted_hello_result(),
            })
            .expect("the Hello answer is written");
        let session_prepare: IpcRequest = serving_frame_reader
            .recv()
            .expect("the session's Prepare arrives");
        serving_frame_writer
            .send(&IpcResponse {
                request_id: Some(2),
                answer_result: IpcResult::Prepared,
            })
            .expect("the Prepare answer is written");
        loop {
            let session_request: IpcRequest = serving_frame_reader
                .recv()
                .expect("the session's Commit arrives");
            if session_request.request_kind == IpcRequestKind::Commit {
                break;
            }
        }
        serving_frame_writer
            .send(&IpcResponse {
                request_id: Some(3),
                answer_result: build_attached_result(client_id, session_id, None, None),
            })
            .expect("the Commit answer is written");
        loop {
            let session_request: IpcRequest = serving_frame_reader
                .recv()
                .expect("the answer receipt arrives");
            if session_request.request_kind != IpcRequestKind::Ping {
                break;
            }
        }
        let joined_ids = join_result_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the join ends")
            .expect("the session joins");
        assert_eq!(joined_ids, (client_id, session_id));

        let IpcRequestKind::Prepare(prepared_kind) = session_prepare.request_kind else {
            panic!("expected a Prepare");
        };
        let IpcRequestKind::Attach {
            viewer_consent: sent_viewer_consent,
            ..
        } = *prepared_kind
        else {
            panic!("expected an Attach");
        };
        assert_eq!(sent_viewer_consent, viewer_consent);
    }
}

#[test]
fn a_remote_join_names_its_placement_target_painted_input_view_and_local_input_mode_pings_every_third_of_the_link_timeout_until_answered_then_says_it_read_the_answer(
) {
    let (client_connection, serving_connection) = connect_test_socket_pair();
    let (client_frame_reader, client_frame_writer) = client_connection.split();
    let (mut serving_frame_reader, mut serving_frame_writer) = serving_connection.split();
    serving_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let client_id = ClientId::new();
    let session_id = SessionId::new();
    let placement_preview_target = PanePlacementPreviewTarget {
        source_pane_id: PaneId::new(),
        destination_tab_id: TabId::new(),
    };
    let painted_input_view = PaintedInputView {
        typed_pane_id: Some(PaneId::new()),
        input_pane_moved_by_others_count: 4,
        dropped_input_request_count: 2,
    };
    let (join_result_sender, join_result_receiver) = mpsc::channel();
    thread::spawn(move || {
        let join_result = join_remote_session(
            remote_client::RemoteLink {
                frame_reader: client_frame_reader,
                frame_writer: client_frame_writer,
                server_address: "host:7654".to_string(),
                local_address: TEST_LOCAL_ADDRESS,
                access_term: None,
            },
            "desk",
            ConnectionToken::generate(),
            &SessionSelector::SessionId(session_id),
            None,
            None,
            TEXT_ONLY_ATTACH_SETTINGS,
            None,
            Some(placement_preview_target),
            Some(painted_input_view),
            true,
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
            MIN_LINK_TIMEOUT_MS,
            &AtomicBool::new(false),
            None,
        );
        let _ = join_result_sender.send(join_result.map(|joined_session| {
            (
                joined_session.attach_answer.client_id,
                joined_session.attach_answer.session_id,
            )
        }));
    });

    let remote_attach: RemoteClientFrame = serving_frame_reader
        .recv()
        .expect("the serving machine's Attach arrives");
    let hello_answer_sent_at = Instant::now();
    serving_frame_writer
        .send(&RemoteServerFrame::Bridged {
            transfer_ticket: None,
        })
        .expect("the Bridged frame is written");
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(1),
            answer_result: build_accepted_hello_result(),
        })
        .expect("the Hello answer is written");
    let session_prepare: IpcRequest = serving_frame_reader
        .recv()
        .expect("the session's Prepare arrives");
    // The Prepare's answer is held back until two pings have arrived.
    let pings_before_prepared: Vec<IpcRequest> = (0..2)
        .map(|_| {
            serving_frame_reader
                .recv()
                .expect("a ping arrives while the Prepare waits")
        })
        .collect();
    let second_ping_delay = hello_answer_sent_at.elapsed();
    let prepared_sent_at = Instant::now();
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(2),
            answer_result: IpcResult::Prepared,
        })
        .expect("the Prepare answer is written");
    let session_commit = loop {
        let session_request: IpcRequest = serving_frame_reader
            .recv()
            .expect("the session's Commit arrives");
        if session_request.request_kind != IpcRequestKind::Ping {
            break session_request;
        }
    };
    // The Commit's answer is held back until two pings have arrived.
    let pings_before_attached: Vec<IpcRequest> = (0..2)
        .map(|_| {
            serving_frame_reader
                .recv()
                .expect("a ping arrives while the Commit waits")
        })
        .collect();
    let second_commit_ping_delay = prepared_sent_at.elapsed();
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(3),
            answer_result: build_attached_result(client_id, session_id, None, None),
        })
        .expect("the Commit answer is written");
    let answer_receipt = loop {
        let session_request: IpcRequest = serving_frame_reader
            .recv()
            .expect("the answer receipt arrives");
        if session_request.request_kind != IpcRequestKind::Ping {
            break session_request;
        }
    };
    let joined_ids = join_result_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the join ends")
        .expect("the session joins");
    assert_eq!(
        answer_receipt,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::AttachAnswerReceived,
        }
    );

    assert_eq!(
        remote_attach,
        RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionId(session_id),
            link_timeout_ms: Some(MIN_LINK_TIMEOUT_MS),
        }
    );
    assert_eq!(session_prepare.request_id, 2);
    let IpcRequestKind::Prepare(prepared_kind) = session_prepare.request_kind else {
        panic!("the second frame is the session's Prepare");
    };
    let IpcRequestKind::Attach {
        link_timeout_ms,
        placement_preview_target: attached_placement_preview_target,
        painted_input_view: attached_painted_input_view,
        is_viewer_local_input_mode_on,
        ..
    } = *prepared_kind
    else {
        panic!("the Prepare carries the session's Attach");
    };
    assert_eq!(
        (
            link_timeout_ms,
            attached_placement_preview_target,
            attached_painted_input_view,
            is_viewer_local_input_mode_on
        ),
        (
            Some(MIN_LINK_TIMEOUT_MS),
            Some(placement_preview_target),
            Some(painted_input_view),
            true
        )
    );
    let join_ping = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::Ping,
    };
    assert_eq!(
        pings_before_prepared,
        vec![join_ping.clone(), join_ping.clone()]
    );
    assert!(
        second_ping_delay >= compute_heartbeat_interval(MIN_LINK_TIMEOUT_MS) * 2,
        "the second ping came {second_ping_delay:?} after the Hello answer"
    );
    assert_eq!(
        session_commit,
        IpcRequest {
            request_id: 3,
            request_kind: IpcRequestKind::Commit,
        }
    );
    assert_eq!(pings_before_attached, vec![join_ping.clone(), join_ping]);
    assert!(
        second_commit_ping_delay >= compute_heartbeat_interval(MIN_LINK_TIMEOUT_MS) * 2,
        "the second ping after the Commit came {second_commit_ping_delay:?} after the Prepare answer"
    );
    assert_eq!(joined_ids, (client_id, session_id));
}

#[test]
fn a_remote_join_writes_the_prepare_before_it_reads_the_hello_answer() {
    let (client_connection, serving_connection) = connect_test_socket_pair();
    let (client_frame_reader, client_frame_writer) = client_connection.split();
    let (mut serving_frame_reader, mut serving_frame_writer) = serving_connection.split();
    serving_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let client_id = ClientId::new();
    let session_id = SessionId::new();
    let (join_result_sender, join_result_receiver) = mpsc::channel();
    thread::spawn(move || {
        let join_result = join_remote_session(
            remote_client::RemoteLink {
                frame_reader: client_frame_reader,
                frame_writer: client_frame_writer,
                server_address: "host:7654".to_string(),
                local_address: TEST_LOCAL_ADDRESS,
                access_term: None,
            },
            "desk",
            ConnectionToken::generate(),
            &SessionSelector::SessionId(session_id),
            None,
            None,
            TEXT_ONLY_ATTACH_SETTINGS,
            None,
            None,
            None,
            false,
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
            MIN_LINK_TIMEOUT_MS,
            &AtomicBool::new(false),
            None,
        );
        let _ = join_result_sender.send(join_result.map(|joined_session| {
            (
                joined_session.attach_answer.client_id,
                joined_session.attach_answer.session_id,
            )
        }));
    });

    let remote_attach: RemoteClientFrame = serving_frame_reader
        .recv()
        .expect("the serving machine's Attach arrives");
    let session_prepare: IpcRequest = serving_frame_reader
        .recv()
        .expect("the session's Prepare arrives before the Hello answer is written");

    assert_eq!(
        remote_attach,
        RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionId(session_id),
            link_timeout_ms: Some(MIN_LINK_TIMEOUT_MS),
        }
    );
    assert_eq!(
        session_prepare,
        build_attach_prepare_request(
            None,
            None,
            TEXT_ONLY_ATTACH_SETTINGS,
            None,
            Some(MIN_LINK_TIMEOUT_MS),
            None,
            None,
            false,
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false
            },
        )
    );

    serving_frame_writer
        .send(&RemoteServerFrame::Bridged {
            transfer_ticket: None,
        })
        .expect("the Bridged frame is written");
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(1),
            answer_result: build_accepted_hello_result(),
        })
        .expect("the Hello answer is written");
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(2),
            answer_result: IpcResult::Prepared,
        })
        .expect("the Prepare answer is written");
    let session_commit: IpcRequest = serving_frame_reader
        .recv()
        .expect("the session's Commit arrives");
    serving_frame_writer
        .send(&IpcResponse {
            request_id: Some(3),
            answer_result: build_attached_result(client_id, session_id, None, None),
        })
        .expect("the Commit answer is written");
    let answer_receipt: IpcRequest = serving_frame_reader
        .recv()
        .expect("the answer receipt arrives");

    assert_eq!(
        session_commit,
        IpcRequest {
            request_id: 3,
            request_kind: IpcRequestKind::Commit,
        }
    );
    assert_eq!(
        answer_receipt,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::AttachAnswerReceived,
        }
    );
    assert_eq!(
        join_result_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the join ends")
            .expect("the session joins"),
        (client_id, session_id)
    );
}

#[test]
fn coming_back_after_a_restart_presents_the_resume_token_and_keeps_the_one_it_minted() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let advertised_endpoint = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), session_id),
    )
    .expect("the stand-in session advertised its socket");

    let joined_session = rejoin_session(
        runtime_directory.path(),
        session_id,
        client_id,
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Some(&ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN)),
        Instant::now() + RESTART_WINDOW_DURATION,
        AttachSettings {
            graphics_support: terminal::GraphicsSupport::Kitty,
            max_frames_per_second: DEFAULT_MAX_FRAMES_PER_SECOND,
        },
        None,
        None,
        None,
        false,
        false,
    )
    .expect("the stand-in session handed the client record back");
    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(
        joined_session.connection_token,
        advertised_endpoint.connection_token
    );
    assert_eq!(
        joined_session.attach_answer.resume_token,
        Some(ConnectionToken::from_secret(MINTED_RESUME_TOKEN))
    );
    drop(joined_session);
    assert_eq!(
        recorded_attach_request
            .lock()
            .expect("the slot outlives every panic")
            .clone(),
        Some(IpcRequestKind::Attach {
            viewport_size: get_terminal_viewport_size(),
            resume_client_id: Some(client_id),
            resume_token: Some(ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN)),
            pane_area: Some(compute_core_pane_area(get_terminal_viewport_size())),
            can_pan_panes: false,
            graphics_capabilities: koshi_ipc::protocol::GraphicsCapabilities {
                supports_kitty: true,
                supports_iterm: false,
                supports_sixel: false,
            },
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: DEFAULT_MAX_FRAMES_PER_SECOND,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,            viewer_consent: ViewerConsent { can_server_act_on_viewer: false, should_auto_forward_ports: false, can_server_write_clipboard: true, should_show_system_notifications: false },

        }),
        "the restart path claims the client record with its token and reports this terminal's capability"
    );
}

/// The Attach that `prepare_request`, a `Prepare` built by
/// [`build_attach_prepare_request`], carries.
#[track_caller]
fn take_prepared_attach(prepare_request: IpcRequest) -> IpcRequestKind {
    assert_eq!(prepare_request.request_id, 2);
    let IpcRequestKind::Prepare(prepared_kind) = prepare_request.request_kind else {
        panic!("expected a Prepare");
    };
    *prepared_kind
}

#[test]
fn attach_asks_for_the_frame_rate_its_settings_name() {
    for max_frames_per_second in [30, 120] {
        let attach_request = build_attach_prepare_request(
            None,
            None,
            AttachSettings {
                graphics_support: terminal::GraphicsSupport::Unsupported,
                max_frames_per_second,
            },
            None,
            None,
            None,
            None,
            false,
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        );
        let IpcRequestKind::Attach {
            max_frames_per_second: sent_max_frames_per_second,
            ..
        } = take_prepared_attach(attach_request)
        else {
            panic!("expected an attach request");
        };
        assert_eq!(sent_max_frames_per_second, max_frames_per_second);
    }
}

#[test]
fn attach_advertises_the_selected_native_protocol() {
    let iterm_attach_request = build_attach_prepare_request(
        None,
        None,
        AttachSettings {
            graphics_support: terminal::GraphicsSupport::Iterm,
            max_frames_per_second: DEFAULT_MAX_FRAMES_PER_SECOND,
        },
        None,
        None,
        None,
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    let sixel_attach_request = build_attach_prepare_request(
        None,
        None,
        AttachSettings {
            graphics_support: terminal::GraphicsSupport::Sixel {
                palette_color_count: 2,
                maximum_pixel_width: None,
                maximum_pixel_height: None,
            },
            max_frames_per_second: DEFAULT_MAX_FRAMES_PER_SECOND,
        },
        None,
        None,
        None,
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );

    let IpcRequestKind::Attach {
        graphics_capabilities,
        ..
    } = take_prepared_attach(iterm_attach_request)
    else {
        panic!("expected an attach request");
    };
    assert_eq!(
        graphics_capabilities,
        koshi_ipc::protocol::GraphicsCapabilities {
            supports_kitty: false,
            supports_iterm: true,
            supports_sixel: false,
        }
    );
    let IpcRequestKind::Attach {
        graphics_capabilities,
        ..
    } = take_prepared_attach(sixel_attach_request)
    else {
        panic!("expected an attach request");
    };
    assert_eq!(
        graphics_capabilities,
        koshi_ipc::protocol::GraphicsCapabilities {
            supports_kitty: false,
            supports_iterm: false,
            supports_sixel: true,
        }
    );
}

#[test]
fn a_restarted_session_that_refuses_the_join_ends_with_that_refusal() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        None,
        Err("this session holds no such client"),
    );

    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        session_id,
        client_id,
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );
    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RefusedAfterRestart(Box::new(
            CliError::IpcUnavailable {
                detail: "this session holds no such client".to_string(),
            }
        )))
    );
}

#[test]
fn a_restarted_session_that_closes_before_answering_the_join_ends_as_restarting() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let listener = Listener::bind(&compute_socket_address(
        runtime_directory.path(),
        session_id,
    ))
    .expect("bind the stand-in session");
    write_session_endpoint_file(
        runtime_directory.path(),
        session_id,
        NEW_CONNECTION_TOKEN,
        std::process::id(),
    );
    let stand_in_session_thread = thread::spawn(move || {
        let mut connection = listener.accept().expect("the client connects");
        let _hello_request: IpcRequest = connection.recv().expect("the client writes its Hello");
    });

    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        session_id,
        ClientId::new(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );
    stand_in_session_thread
        .join()
        .expect("the stand-in session read the Hello and closed");

    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::Restarting)
    );
}

#[test]
fn a_restarted_session_whose_new_socket_takes_no_connection_ends_as_restarting() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    write_session_endpoint_file(
        runtime_directory.path(),
        session_id,
        NEW_CONNECTION_TOKEN,
        std::process::id(),
    );

    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        session_id,
        ClientId::new(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );

    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::Restarting)
    );
}

#[test]
fn a_restarted_session_that_never_answers_the_join_ends_as_restarting_at_the_deadline() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let listener = Listener::bind(&compute_socket_address(
        runtime_directory.path(),
        session_id,
    ))
    .expect("bind the stand-in session");
    write_session_endpoint_file(
        runtime_directory.path(),
        session_id,
        NEW_CONNECTION_TOKEN,
        std::process::id(),
    );
    let stand_in_session_thread = thread::spawn(move || {
        let mut connection = listener.accept().expect("the client connects");
        let mut unanswered_request_count = 0_usize;
        while connection.recv::<IpcRequest>().is_ok() {
            unanswered_request_count += 1;
        }
        unanswered_request_count
    });
    // The connect and both writes of the client run inside this time, on a
    // machine that runs other tests too.
    let restart_deadline = Instant::now() + Duration::from_secs(3);

    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        session_id,
        ClientId::new(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        restart_deadline,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );
    let rejoin_returned_at = Instant::now();

    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::Restarting)
    );
    assert!(rejoin_returned_at >= restart_deadline);
    assert!(rejoin_returned_at < restart_deadline + Duration::from_secs(2));
    assert_eq!(
        stand_in_session_thread
            .join()
            .expect("the stand-in session read until the client closed"),
        2,
        "the client wrote its Hello and its Attach, then closed at the deadline"
    );
}

#[test]
fn a_viewer_whose_restarted_session_refuses_the_join_ends_with_that_refusal() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        None,
        Err("this session holds no such client"),
    );

    let (attachment_ending, _client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        ClientId::new(),
        build_test_client(),
        &mut build_test_screen(),
    );

    assert_eq!(
        attachment_ending,
        AttachmentEnding::RefusedAfterRestart(Box::new(CliError::IpcUnavailable {
            detail: "this session holds no such client".to_string(),
        }))
    );
}

#[test]
fn a_restarted_session_that_mints_a_new_client_is_joined_as_that_client() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let minted_client_id = ClientId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        None,
        Ok(minted_client_id),
    );
    let advertised_endpoint = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), session_id),
    )
    .expect("the stand-in session advertised its socket");

    let joined_session = rejoin_session(
        runtime_directory.path(),
        session_id,
        ClientId::new(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    )
    .expect("the restarted session is joined as the client it minted");
    assert_eq!(joined_session.attach_answer.client_id, minted_client_id);
    assert_eq!(
        joined_session.connection_token,
        advertised_endpoint.connection_token
    );
    drop(joined_session);
}

#[test]
fn a_viewer_whose_restarted_session_mints_a_new_client_goes_on_as_that_client() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let minted_client_id = ClientId::new();
    let recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        None,
        Ok(minted_client_id),
    );

    // The stand-in session answers the viewer's resize with a response frame,
    // which the event stream cannot read, so the new connection ends there.
    let (attachment_ending, client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        build_test_client(),
        &mut build_test_screen(),
    );

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    assert_eq!(client.get_client_id(), minted_client_id);
    let IpcRequestKind::Attach {
        resume_client_id,
        resume_token,
        ..
    } = recorded_attach_request
        .lock()
        .expect("the slot outlives every panic")
        .clone()
        .expect("the viewer joined the restarted session")
    else {
        panic!("the recorded request is an attach");
    };
    assert_eq!(resume_client_id, Some(client_id));
    assert_eq!(
        resume_token,
        Some(ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN))
    );
}

#[test]
fn a_viewer_that_rejoins_after_a_restart_keeps_the_toast_of_a_pane_the_answer_lists_as_waiting() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let _recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let mut client = build_test_client();
    let mut session_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    client
        .take_session_notification_queue(session_id, &session_notification_queue, &[], &|_| false)
        .expect("the attach answer's queue is the session's");
    let posted_entry = session_notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(build_attached_held_pane().pane_id),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    client
        .take_session_notification_post(
            session_notification_queue.get_revision(),
            posted_entry,
            &|_| false,
        )
        .expect("the post names the queue the viewer took");

    let (attachment_ending, mut client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        client,
        &mut build_test_screen(),
    );
    client.advance_notification_clocks(Instant::now(), false, &|_| false);

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    assert_eq!(
        client.get_notification_history().find_shown_toast_number(),
        Some(0)
    );
}

#[test]
fn a_viewer_in_pane_placement_mode_names_its_placement_target_and_local_input_mode_in_the_attach_after_a_restart(
) {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let placement_preview_target = PanePlacementPreviewTarget {
        source_pane_id: PaneId::new(),
        destination_tab_id: TabId::new(),
    };
    let mut client = build_test_client();
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id: placement_preview_target.source_pane_id,
        source_tab_id: Some(TabId::new()),
        destination_tab_id: placement_preview_target.destination_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });

    // The stand-in session answers the viewer's resize with a response frame,
    // which the event stream cannot read, so the new connection ends there.
    let (attachment_ending, _client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        client,
        &mut build_test_screen(),
    );

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    let IpcRequestKind::Attach {
        placement_preview_target: attached_placement_preview_target,
        is_viewer_local_input_mode_on,
        ..
    } = recorded_attach_request
        .lock()
        .expect("the slot outlives every panic")
        .clone()
        .expect("the viewer joined the restarted session")
    else {
        panic!("the recorded request is an attach");
    };
    assert_eq!(
        (
            attached_placement_preview_target,
            is_viewer_local_input_mode_on
        ),
        (Some(placement_preview_target), true)
    );
}

/// A viewer whose notification center is open when the session restarts
/// closes the center with the link. The attach after the restart says that no
/// local input mode is on.
#[test]
fn a_viewer_with_its_notification_center_open_closes_it_and_names_no_local_input_mode_in_the_attach_after_a_restart(
) {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let mut client = build_test_client();
    client.notification_history.open_notification_center(true);
    assert_eq!(
        client.find_viewer_local_input_mode(),
        Some(LockMode::NotificationCenter)
    );

    let (attachment_ending, client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        client,
        &mut build_test_screen(),
    );

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    let IpcRequestKind::Attach {
        is_viewer_local_input_mode_on,
        ..
    } = recorded_attach_request
        .lock()
        .expect("the slot outlives every panic")
        .clone()
        .expect("the viewer joined the restarted session")
    else {
        panic!("the recorded request is an attach");
    };
    assert!(!is_viewer_local_input_mode_on);
    assert_eq!(client.find_viewer_local_input_mode(), None);
}

/// A viewer whose newest painted frame showed pane 3 taking its input, with
/// input pane move count `4` and dropped count `2`, names that view in the
/// attach after a restart. The new connection paints no frame, so the viewer
/// keeps that view and its reads carry the move count `4`.
#[test]
fn a_viewer_names_the_input_view_of_its_newest_painted_frame_in_the_attach_after_a_restart() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let painted_input_view = PaintedInputView {
        typed_pane_id: Some(PaneId::new()),
        input_pane_moved_by_others_count: 4,
        dropped_input_request_count: 2,
    };
    let mut client = build_test_client();
    client.record_painted_input_view(painted_input_view, SystemTime::UNIX_EPOCH);

    let (attachment_ending, client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        client,
        &mut build_test_screen(),
    );

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    let IpcRequestKind::Attach {
        painted_input_view: attached_painted_input_view,
        ..
    } = recorded_attach_request
        .lock()
        .expect("the slot outlives every panic")
        .clone()
        .expect("the viewer joined the restarted session")
    else {
        panic!("the recorded request is an attach");
    };
    assert_eq!(attached_painted_input_view, Some(painted_input_view));
    assert_eq!(client.get_painted_input_view(), Some(painted_input_view));
    assert_eq!(
        client
            .get_input_read_clock()
            .get_painted_input_pane_moved_by_others_count(),
        4
    );
}

/// A paint is rejected, and the frame with move count `5` and dropped count
/// `3` still waits to be painted when the session restarts. The viewer never
/// paints it: the attach names no painted view, the viewer records none, and
/// no dropped-keys warning posts.
#[test]
fn a_frame_left_unpainted_when_the_session_restarts_is_never_painted() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let mut client = build_test_client();
    let mut screen = build_failing_screen();
    let mut unpainted_frame = build_test_painted_frame();
    unpainted_frame
        .client_snapshot
        .input_pane_moved_by_others_count = 5;
    unpainted_frame.client_snapshot.dropped_input_request_count = 3;
    screen.paint_driver.backend.should_fail_draw = true;
    assert_eq!(
        screen.draw_painted_frame(&mut client, Box::new(unpainted_frame)),
        None,
        "the backend rejects the frame"
    );
    screen.paint_driver.backend.should_fail_draw = false;

    let (attachment_ending, client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        client,
        &mut screen,
    );

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    let IpcRequestKind::Attach {
        painted_input_view, ..
    } = recorded_attach_request
        .lock()
        .expect("the slot outlives every panic")
        .clone()
        .expect("the viewer joined the restarted session")
    else {
        panic!("the recorded request is an attach");
    };
    assert_eq!(painted_input_view, None);
    assert_eq!(client.get_painted_input_view(), None);
    assert_eq!(
        client
            .get_notification_history()
            .list_merged_entries()
            .count(),
        0
    );
}

#[test]
fn another_local_users_restarting_session_is_not_waited_for() {
    let runtime_directory = build_test_runtime_directory();
    let redial_started_at = Instant::now();

    // The empty token is what a session another local user started is reached
    // with: this user reads no endpoint file for it, so there is none to watch.
    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        SessionId::new(),
        ClientId::new(),
        &ConnectionToken::from_secret(""),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );

    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::Restarting)
    );
    assert!(
        redial_started_at.elapsed() < Duration::from_secs(1),
        "no wait was spent on a session this client cannot watch"
    );
}

#[test]
fn a_restart_this_client_cannot_come_back_from_reports_the_restart_and_the_attach_command() {
    let session_id = SessionId::new();
    let ending_error = report_attachment_ending(
        &build_local_home(),
        AttachmentEnding::Restarting,
        session_id,
        None,
    )
    .expect_err("a restart with no way back is an error");
    assert_eq!(
        ending_error.to_string(),
        format!(
            "The session restarted, and this client could not reconnect to it.\n  Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join {session_id}`."
        )
    );
    assert_eq!(CliExitCode::from(&ending_error), CliExitCode::RuntimeAction);
}

#[test]
fn a_restart_whose_new_image_refuses_this_client_reports_the_refusal_and_the_attach_command() {
    let session_id = SessionId::new();
    let ending_error = report_attachment_ending(
        &build_local_home(),
        AttachmentEnding::RefusedAfterRestart(Box::new(CliError::IpcUnavailable {
            detail: "this session holds no such client".to_string(),
        })),
        session_id,
        None,
    )
    .expect_err("a refused restart is an error");
    assert_eq!(
        ending_error.to_string(),
        format!(
            "The session restarted and refused this client: IPC unavailable: this session holds no such client.\n  Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join {session_id}`."
        )
    );
    assert_eq!(CliExitCode::from(&ending_error), CliExitCode::RuntimeAction);
}

/// The sentence a session that speaks only a newer protocol refuses this
/// client's Hello with.
const PROTOCOL_VERSION_REFUSAL_MESSAGE: &str =
    "the client speaks an older protocol than this session";

#[test]
fn a_dial_refused_for_the_old_token_joins_once_the_session_advertises_its_own() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let session_thread = spawn_session_listening_before_it_advertises(
        runtime_directory.path(),
        session_id,
        OLD_CONNECTION_TOKEN,
        NEW_CONNECTION_TOKEN,
        move |request_kind| {
            assert_eq!(request_kind.get_request_kind_name(), "Attach");
            build_attached_result(client_id, session_id, None, None)
        },
    );

    let joined_session = dial_session(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        &SessionSelector::SessionId(session_id),
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        30_000,
        &[],
        false,
        None,
        false,
        None,
    )
    .expect("the second dial presents the session's own token");

    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(joined_session.attach_answer.session_id, session_id);
    assert_eq!(
        joined_session.connection_token,
        ConnectionToken::from_secret(NEW_CONNECTION_TOKEN)
    );
    drop(joined_session);
    session_thread.join().expect("the stand-in session exits");
}

#[test]
fn a_first_join_whose_connection_ends_after_its_commit_reports_the_lost_connection() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let listener = Listener::bind(&compute_socket_address(
        runtime_directory.path(),
        session_id,
    ))
    .expect("bind the stand-in session");
    write_session_endpoint_file(
        runtime_directory.path(),
        session_id,
        NEW_CONNECTION_TOKEN,
        std::process::id(),
    );
    let session_thread = thread::spawn(move || {
        let mut connection = listener.accept().expect("the client connects");
        for ipc_result in [build_accepted_hello_result(), IpcResult::Prepared] {
            let request: IpcRequest = connection.recv().expect("the client asks");
            connection
                .send(&IpcResponse {
                    request_id: Some(request.request_id),
                    answer_result: ipc_result,
                })
                .expect("the client reads the answer");
        }
        let commit_request: IpcRequest = connection.recv().expect("the client commits");
        assert_eq!(commit_request.request_kind, IpcRequestKind::Commit);
    });

    let dial_error = dial_session(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        &SessionSelector::SessionId(session_id),
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        30_000,
        &[],
        false,
        None,
        false,
        None,
    )
    .map(|joined_session| joined_session.attach_answer.client_id)
    .expect_err("the session closes the connection with no answer");

    session_thread.join().expect("the stand-in session exits");
    assert_eq!(
        dial_error.to_string(),
        "IPC unavailable: ipc peer disconnected"
    );
    assert_eq!(CliExitCode::from(&dial_error), CliExitCode::IpcUnavailable);
}

#[test]
fn a_restarted_session_that_refuses_this_protocol_version_is_a_restart_into_an_incompatible_build_carrying_the_claim(
) {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        Some(PROTOCOL_VERSION_REFUSAL_MESSAGE),
        Ok(ClientId::new()),
    );

    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        session_id,
        client_id,
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Some(&ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN)),
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );
    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RestartedIntoIncompatibleBuild {
            rejoin_claim: Some(RejoinClaim {
                client_id,
                resume_token: ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN),
            }),
        })
    );
}

#[test]
fn a_restart_into_an_incompatible_build_with_no_resume_token_carries_no_claim() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        Some(PROTOCOL_VERSION_REFUSAL_MESSAGE),
        Ok(ClientId::new()),
    );

    let rejoin_result = rejoin_session(
        runtime_directory.path(),
        session_id,
        ClientId::new(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        Instant::now() + RESTART_WINDOW_DURATION,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        false,
    );
    assert_eq!(
        rejoin_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RestartedIntoIncompatibleBuild { rejoin_claim: None })
    );
}

#[test]
fn a_viewer_whose_restarted_session_refuses_its_protocol_version_ends_as_a_restart_into_an_incompatible_build(
) {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        Some(PROTOCOL_VERSION_REFUSAL_MESSAGE),
        Ok(client_id),
    );

    let (attachment_ending, _client) = run_local_attachment_through_restart(
        runtime_directory.path(),
        session_id,
        client_id,
        build_test_client(),
        &mut build_test_screen(),
    );

    assert_eq!(
        attachment_ending,
        AttachmentEnding::RestartedIntoIncompatibleBuild {
            rejoin_claim: Some(RejoinClaim {
                client_id,
                resume_token: ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN),
            }),
        }
    );
}

/// Run one attachment of `session_id` on this machine as `client_id` whose first
/// frame is `Restarting`, drawing on `screen`, and hand back how it ended and
/// the viewer it ran.
///
/// The viewer comes back on the socket a [`spawn_restarted_session`] stand-in
/// advertises in `runtime_directory`.
fn run_local_attachment_through_restart<B: Backend>(
    runtime_directory: &Path,
    session_id: SessionId,
    client_id: ClientId,
    mut client: Client,
    screen: &mut Screen<B>,
) -> (AttachmentEnding, Client) {
    client.set_client_id(client_id);
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    incoming_sender
        .send(build_session_event_incoming(SessionEvent::Restarting))
        .expect("the loop's queue takes the restart frame");
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    let attachment_ending = run_attachment(
        &Home::Local {
            runtime_directory: runtime_directory.to_path_buf(),
            owner_user_id: None,
        },
        session_id,
        client_id,
        ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Some(ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN)),
        &mut client,
        screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );
    (attachment_ending, client)
}

#[test]
fn a_restart_into_an_incompatible_build_returns_only_after_the_router_restarts() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        Some(PROTOCOL_VERSION_REFUSAL_MESSAGE),
        Ok(client_id),
    );
    let router_runtime_directory = runtime_directory.path().to_path_buf();
    let router_restart = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        let router_restarted_at = Instant::now();
        write_router_endpoint_file(&router_runtime_directory, NEW_CONNECTION_TOKEN);
        router_restarted_at
    });

    let reconnect_result = reconnect_after_restart(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        session_id,
        client_id,
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        &[],
        false,
        30_000,
        &AtomicBool::new(false),
    );
    let reconnect_returned_at = Instant::now();

    assert_eq!(
        reconnect_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RestartedIntoIncompatibleBuild { rejoin_claim: None })
    );
    let router_restarted_at = router_restart.join().expect("the router restart ran");
    assert!(
        reconnect_returned_at >= router_restarted_at,
        "the reconnect returned before the router advertised its new token"
    );
}

#[test]
fn a_restart_into_an_incompatible_build_with_no_router_running_returns_at_once() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let _recorded_attach_request = spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        Some(PROTOCOL_VERSION_REFUSAL_MESSAGE),
        Ok(client_id),
    );
    let reconnect_started_at = Instant::now();

    let reconnect_result = reconnect_after_restart(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        session_id,
        client_id,
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        None,
        false,
        &[],
        false,
        30_000,
        &AtomicBool::new(false),
    );

    assert_eq!(
        reconnect_result.map(|joined_session| joined_session.attach_answer.client_id),
        Err(AttachmentEnding::RestartedIntoIncompatibleBuild { rejoin_claim: None })
    );
    assert!(
        reconnect_started_at.elapsed() < Duration::from_secs(1),
        "no router wait runs when no router was advertised"
    );
}

#[test]
fn a_restart_into_an_incompatible_build_with_no_client_path_reports_the_attach_command() {
    let session_id = SessionId::new();
    let ending_error = report_attachment_ending(
        &build_local_home(),
        AttachmentEnding::RestartedIntoIncompatibleBuild { rejoin_claim: None },
        session_id,
        None,
    )
    .expect_err("with no path to run, the restart is an error");
    assert_eq!(
        ending_error.to_string(),
        format!(
            "the session restarted into another koshi build, and this client could not reconnect to the session: this client could not read the path it was started from.\n  Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join {session_id}`."
        )
    );
    assert_eq!(CliExitCode::from(&ending_error), CliExitCode::RuntimeAction);
}

#[test]
fn a_restart_into_an_incompatible_build_whose_client_path_cannot_start_reports_why_and_the_attach_command(
) {
    let session_id = SessionId::new();
    // A fresh directory holds no program at this path.
    let empty_directory = build_test_runtime_directory();
    let missing_executable_path = empty_directory.path().join("koshi");
    let expected_start_error = std::process::Command::new(&missing_executable_path)
        .status()
        .expect_err("no program is at that path");

    let ending_error = report_attachment_ending(
        &build_local_home(),
        AttachmentEnding::RestartedIntoIncompatibleBuild { rejoin_claim: None },
        session_id,
        Some(&ExecutableWatch::from_executable_path(
            missing_executable_path.clone(),
            "1.0.0",
        )),
    )
    .expect_err("a command that cannot start is an error");
    assert_eq!(
        ending_error.to_string(),
        format!(
            "the session restarted into another koshi build, and this client could not reconnect to the session: could not start {}: {expected_start_error}.\n  Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join {session_id}`.",
            missing_executable_path.display()
        )
    );
    assert_eq!(CliExitCode::from(&ending_error), CliExitCode::RuntimeAction);
}

#[test]
fn the_attach_command_runs_the_client_executable_with_the_session_id_and_no_pane_marker() {
    let session_id = SessionId::new();
    let attach_command = build_attach_command(
        Path::new("/home/user/bin/koshi"),
        &build_local_home(),
        session_id,
        None,
    );

    assert_eq!(
        attach_command.get_program(),
        std::ffi::OsStr::new("/home/user/bin/koshi")
    );
    assert_eq!(
        attach_command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<String>>(),
        vec![String::from("join"), session_id.to_string()]
    );
    assert_eq!(
        attach_command.get_envs().collect::<Vec<_>>(),
        vec![
            (std::ffi::OsStr::new("KOSHI"), None),
            (
                std::ffi::OsStr::new("KOSHI_REJOIN_CERTIFICATE_FINGERPRINT"),
                None,
            ),
            (std::ffi::OsStr::new("KOSHI_REJOIN_CLIENT_ID"), None),
            (std::ffi::OsStr::new("KOSHI_REJOIN_TOKEN"), None),
        ],
        "the command removes the pane marker and every rejoin variable, and sets none"
    );
}

#[test]
fn the_attach_command_carries_the_claim_in_the_environment_and_not_in_its_arguments() {
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let rejoin_claim = RejoinClaim {
        client_id,
        resume_token: ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN),
    };

    let attach_command = build_attach_command(
        Path::new("/home/user/bin/koshi"),
        &build_local_home(),
        session_id,
        Some(&rejoin_claim),
    );

    assert_eq!(
        attach_command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<String>>(),
        vec![String::from("join"), session_id.to_string()]
    );
    let client_id_text = client_id.to_string();
    assert_eq!(
        attach_command.get_envs().collect::<Vec<_>>(),
        vec![
            (std::ffi::OsStr::new("KOSHI"), None),
            (
                std::ffi::OsStr::new("KOSHI_REJOIN_CERTIFICATE_FINGERPRINT"),
                None,
            ),
            (
                std::ffi::OsStr::new("KOSHI_REJOIN_CLIENT_ID"),
                Some(std::ffi::OsStr::new(&client_id_text)),
            ),
            (
                std::ffi::OsStr::new("KOSHI_REJOIN_TOKEN"),
                Some(std::ffi::OsStr::new(PREVIOUS_RESUME_TOKEN)),
            ),
        ]
    );
}

#[test]
fn the_attach_command_of_a_remote_session_names_every_known_address_and_the_certificate() {
    let session_id = SessionId::new();
    let server_addresses = ServerAddresses::try_from(vec![
        "192.0.2.20:7654".to_string(),
        "[2001:db8::7]:7654".to_string(),
    ])
    .expect("two addresses");
    let attach_command = build_attach_command(
        Path::new("/home/user/bin/koshi"),
        &Home::Remote {
            saved_server_handle: SavedServerHandle::from_store_directory(
                PathBuf::from("/koshi-test-missing-data-directory"),
                server_addresses,
                Some("ab".repeat(32)),
            ),
        },
        session_id,
        None,
    );

    assert_eq!(
        attach_command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<String>>(),
        vec![
            String::from("join"),
            String::from("--remote"),
            String::from("192.0.2.20:7654,[2001:db8::7]:7654"),
            session_id.to_string(),
        ]
    );
    let certificate_fingerprint = "ab".repeat(32);
    assert_eq!(
        attach_command.get_envs().collect::<Vec<_>>(),
        vec![
            (std::ffi::OsStr::new("KOSHI"), None),
            (
                std::ffi::OsStr::new("KOSHI_REJOIN_CERTIFICATE_FINGERPRINT"),
                Some(std::ffi::OsStr::new(&certificate_fingerprint)),
            ),
            (std::ffi::OsStr::new("KOSHI_REJOIN_CLIENT_ID"), None),
            (std::ffi::OsStr::new("KOSHI_REJOIN_TOKEN"), None),
        ]
    );
}

#[test]
fn a_redial_refused_for_this_build_ends_with_the_refusal_and_the_claim() {
    let rejoin_claim = build_test_rejoin_claim();
    let outdated_koshi_answer = build_redial_answer(
        Err(DialError::Refused(CliError::OutdatedKoshi {
            detail: "a newer koshi wrote the saved servers".to_string(),
        })),
        rejoin_claim.client_id,
        Some(&rejoin_claim.resume_token),
    );
    let refused_protocol_answer = build_redial_answer(
        Err(DialError::Refused(CliError::ProtocolVersionRefused {
            detail: "this session speaks protocol version 9".to_string(),
        })),
        rejoin_claim.client_id,
        None,
    );

    let RejoinAnswer::Ended(outdated_koshi_ending) = outdated_koshi_answer else {
        panic!("a refused dial ends the redial");
    };
    assert_eq!(
        outdated_koshi_ending,
        AttachmentEnding::RemoteRefusedThisBuild {
            refusal: Box::new(CliError::OutdatedKoshi {
                detail: "a newer koshi wrote the saved servers".to_string(),
            }),
            rejoin_claim: Some(rejoin_claim),
        }
    );
    let RejoinAnswer::Ended(refused_protocol_ending) = refused_protocol_answer else {
        panic!("a refused dial ends the redial");
    };
    assert_eq!(
        refused_protocol_ending,
        AttachmentEnding::RemoteRefusedThisBuild {
            refusal: Box::new(CliError::ProtocolVersionRefused {
                detail: "this session speaks protocol version 9".to_string(),
            }),
            rejoin_claim: None,
        }
    );
}

/// The ending of a remote viewer whose dial was refused with
/// [`CliError::OutdatedKoshi`] reading `refusal_detail`.
fn build_outdated_koshi_ending(
    refusal_detail: &str,
    rejoin_claim: Option<RejoinClaim>,
) -> AttachmentEnding {
    AttachmentEnding::RemoteRefusedThisBuild {
        refusal: Box::new(CliError::OutdatedKoshi {
            detail: refusal_detail.to_string(),
        }),
        rejoin_claim,
    }
}

#[test]
fn two_refusals_of_this_build_are_equal_only_with_the_same_text_and_claim() {
    let rejoin_claim = build_test_rejoin_claim();

    assert_eq!(
        build_outdated_koshi_ending("too old", Some(rejoin_claim.clone())),
        build_outdated_koshi_ending("too old", Some(rejoin_claim.clone()))
    );
    assert_ne!(
        build_outdated_koshi_ending("too old", Some(rejoin_claim.clone())),
        build_outdated_koshi_ending("far too old", Some(rejoin_claim.clone()))
    );
    assert_ne!(
        build_outdated_koshi_ending("too old", Some(rejoin_claim)),
        build_outdated_koshi_ending("too old", None)
    );
}

#[test]
fn a_refused_build_reports_the_refusal_when_no_other_build_can_take_over() {
    let session_id = SessionId::new();
    let program_directory = build_test_runtime_directory();
    let same_program_path = program_directory.path().join("koshi");
    std::fs::write(&same_program_path, "this build").expect("the program file is written");
    let same_program_watch = ExecutableWatch::from_executable_path(same_program_path, "1.0.0");
    let replaced_program_path = program_directory.path().join("replaced-koshi");
    let replaced_program_watch =
        ExecutableWatch::from_executable_path(replaced_program_path.clone(), "1.0.0");
    std::fs::write(&replaced_program_path, "another build").expect("the program file is written");

    for (rejoin_claim, client_executable_watch) in [
        (Some(build_test_rejoin_claim()), None),
        (Some(build_test_rejoin_claim()), Some(&same_program_watch)),
        (None, Some(&replaced_program_watch)),
    ] {
        let ending_error = report_attachment_ending(
            &build_remote_home(),
            build_outdated_koshi_ending(
                "the koshi on host:7654 runs a newer release",
                rejoin_claim,
            ),
            session_id,
            client_executable_watch,
        )
        .expect_err("a refused build is an error");
        assert_eq!(
            ending_error.to_string(),
            format!(
                "the koshi on host:7654 runs a newer release\n  The session continues without you.\n  {}",
                build_reattach_instructions(&build_remote_home(), session_id)
            )
        );
        assert_eq!(CliExitCode::from(&ending_error), CliExitCode::RuntimeAction);
    }
}

#[test]
fn a_refused_build_whose_replaced_program_cannot_start_reports_why_and_the_way_back() {
    let session_id = SessionId::new();
    let program_directory = build_test_runtime_directory();
    let program_path = program_directory.path().join("koshi");
    let client_executable_watch =
        ExecutableWatch::from_executable_path(program_path.clone(), "1.0.0");
    // A directory at the path is another file there, and it does not run.
    std::fs::create_dir(&program_path).expect("a directory is made at the program path");
    let expected_start_error = std::process::Command::new(&program_path)
        .status()
        .expect_err("a directory does not run");

    let ending_error = report_attachment_ending(
        &build_remote_home(),
        build_outdated_koshi_ending("too old", Some(build_test_rejoin_claim())),
        session_id,
        Some(&client_executable_watch),
    )
    .expect_err("a command that cannot start is an error");
    assert_eq!(
        ending_error.to_string(),
        format!(
            "another koshi build is installed now, and this client could not reconnect to the \
             session: could not start {}: {expected_start_error}.\n  {}",
            program_path.display(),
            build_reattach_instructions(&build_remote_home(), session_id)
        )
    );
}

/// Write a saved-server store of one format newer than this build reads under
/// `data_directory`.
fn write_newer_server_store(data_directory: &Path) {
    let server_store_path = koshi_ipc::remote_servers::resolve_server_store_path(data_directory);
    std::fs::create_dir_all(server_store_path.parent().expect("the store's directory"))
        .expect("the store's directory is made");
    std::fs::write(
        &server_store_path,
        format!(
            r#"{{"store_format":{}}}"#,
            koshi_ipc::remote_servers::SERVER_STORE_FORMAT + 1
        ),
    )
    .expect("a newer koshi writes the store");
}

#[test]
fn a_viewer_whose_build_is_refused_ends_its_forwards_before_the_attachment_ends() {
    let data_directory = build_test_runtime_directory();
    write_newer_server_store(data_directory.path());
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);
    // Stands in for the forward worker: gives whether an `EndAll` job arrived
    // before the job queue closed.
    let forward_worker = thread::spawn(move || {
        for forward_worker_job in forward_job_receiver {
            if let forward_worker::ForwardWorkerJob::EndAll { finished_sender } = forward_worker_job
            {
                let _ = finished_sender.send(());
                return true;
            }
        }
        false
    });
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    incoming_sender
        .send(Incoming::Frame {
            connection_index: INITIAL_CONNECTION_INDEX,
            session_event_result: Err(IpcError::Disconnected),
        })
        .expect("the loop's channel takes it");
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    let attachment_ending = run_attachment(
        &Home::Remote {
            saved_server_handle: SavedServerHandle::from_store_directory(
                data_directory.path().to_path_buf(),
                ServerAddresses::from_single_address("laptop.local:7654".to_string()),
                None,
            ),
        },
        SessionId::new(),
        client_id,
        ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        &mut client,
        &mut build_test_screen(),
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );
    drop(uplink);

    let AttachmentEnding::RemoteRefusedThisBuild {
        refusal,
        rejoin_claim: None,
    } = attachment_ending
    else {
        panic!("a store from a newer koshi refuses this build");
    };
    assert!(matches!(*refusal, CliError::OutdatedKoshi { .. }));
    assert!(
        forward_worker.join().expect("the stand-in ends"),
        "the forwards end with the attachment"
    );
}

#[test]
fn a_store_from_a_newer_koshi_gives_the_way_back_with_that_koshi() {
    let data_directory = build_test_runtime_directory();
    write_newer_server_store(data_directory.path());
    let session_id = SessionId::new();

    assert_eq!(
        build_reattach_instructions(
            &Home::Remote {
                saved_server_handle: SavedServerHandle::from_store_directory(
                    data_directory.path().to_path_buf(),
                    ServerAddresses::from_single_address("laptop.local:7654".to_string()),
                    None,
                ),
            },
            session_id
        ),
        format!(
            "With the newer koshi: Run `koshi join --remote laptop.local:7654` to see that server's sessions. If session {session_id} is among them, reattach with `koshi join --remote laptop.local:7654 {session_id}`."
        )
    );
}

#[test]
fn a_dial_after_a_relaunch_goes_out_again_while_the_link_is_down() {
    let dial_started_at = Instant::now();
    let mut dial_count = 0_u32;
    let dial_result = dial_after_relaunch(RESTART_WINDOW_DURATION, || {
        dial_count += 1;
        if dial_count == 1 {
            return Err(DialError::Unreachable(CliError::IpcUnavailable {
                detail: "network is unreachable".to_string(),
            }));
        }
        Ok(dial_count)
    });

    let Ok(joined_dial) = dial_result else {
        panic!("the second dial joins");
    };
    assert_eq!(joined_dial, 2);
    assert!(dial_started_at.elapsed() >= Duration::from_secs(2));
}

#[test]
fn a_dial_after_a_relaunch_goes_out_again_while_the_server_restarts_into_its_new_build() {
    for older_server_refusal in [
        CliError::OutdatedServer {
            detail: "the koshi on host:7654 runs an older release".to_string(),
        },
        CliError::ProtocolVersionRefused {
            detail: "this session speaks protocol version 6".to_string(),
        },
    ] {
        let mut first_refusal = Some(older_server_refusal);
        let dial_result =
            dial_after_relaunch(RESTART_WINDOW_DURATION, || match first_refusal.take() {
                Some(older_server_refusal) => Err(DialError::Refused(older_server_refusal)),
                None => Ok("joined"),
            });
        assert!(matches!(dial_result, Ok("joined")));
    }
}

#[test]
fn a_dial_after_a_relaunch_stops_at_a_refusal_another_dial_cannot_change() {
    for (restart_window_duration, dial_refusal) in [
        // The restart window of an older server is over at its first refusal.
        (
            Duration::ZERO,
            CliError::OutdatedServer {
                detail: "refused".to_string(),
            },
        ),
        (
            RESTART_WINDOW_DURATION,
            CliError::OutdatedKoshi {
                detail: "refused".to_string(),
            },
        ),
        (
            RESTART_WINDOW_DURATION,
            CliError::Runtime {
                detail: "refused".to_string(),
            },
        ),
    ] {
        let mut dial_refusal = Some(dial_refusal);
        let dial_result: Result<(), DialError> =
            dial_after_relaunch(restart_window_duration, || {
                Err(DialError::Refused(
                    dial_refusal.take().expect("one dial goes out"),
                ))
            });
        let Err(DialError::Refused(reported_refusal)) = dial_result else {
            panic!("the refusal is the answer");
        };
        assert_eq!(reported_refusal.to_string(), "refused");
    }
}

#[test]
fn a_first_dial_with_a_claim_names_the_client_and_presents_its_token() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let recorded_attach_request =
        spawn_restarted_session(runtime_directory.path(), session_id, None, Ok(client_id));
    let rejoin_claim = RejoinClaim {
        client_id,
        resume_token: ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN),
    };

    let joined_session = dial_session(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        &SessionSelector::SessionId(session_id),
        Some(&rejoin_claim),
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        None,
        30_000,
        &[],
        false,
        None,
        false,
        None,
    )
    .expect("the session accepts the attach");

    assert_eq!(joined_session.attach_answer.client_id, client_id);
    let recorded_attach_request = recorded_attach_request
        .lock()
        .expect("the slot outlives every panic")
        .clone();
    let Some(IpcRequestKind::Attach {
        resume_client_id,
        resume_token,
        ..
    }) = recorded_attach_request
    else {
        panic!("expected the session to record an Attach");
    };
    assert_eq!(resume_client_id, Some(client_id));
    assert_eq!(
        resume_token,
        Some(ConnectionToken::from_secret(PREVIOUS_RESUME_TOKEN))
    );
}

#[test]
fn a_target_with_a_slash_that_is_not_an_owned_session_id_is_refused() {
    let runtime_directory = build_test_runtime_directory();

    let target_result =
        resolve_local_session_target(runtime_directory.path(), None, "1001/quiet-lake");

    let Err(CliError::InvalidArgs { detail }) = target_result else {
        panic!("expected InvalidArgs, got {target_result:?}");
    };
    assert_eq!(
        detail,
        "expected `<user id>/session-<uuid>`, such as `1001/session-<uuid>`"
    );
}

/// A shared directory under `runtime_directory` that is a link to itself, and
/// the error its read gives. A lookup that reads it fails naming it.
#[cfg(unix)]
fn build_unreadable_shared_directory(runtime_directory: &Path) -> (PathBuf, std::io::Error) {
    let shared_directory_link = runtime_directory.join("shared-link");
    std::os::unix::fs::symlink(&shared_directory_link, &shared_directory_link)
        .expect("link the path to itself");
    let link_read_error =
        std::fs::read_dir(&shared_directory_link).expect_err("a link to itself cannot be listed");
    (shared_directory_link, link_read_error)
}

#[cfg(unix)]
#[test]
fn attaching_a_session_of_this_user_reads_no_shared_directory() {
    // Only the passed `koshi.kdl` names a shared directory, and its read fails.
    let runtime_directory = build_test_runtime_directory();
    let (shared_directory_link, _) = build_unreadable_shared_directory(runtime_directory.path());
    let loaded_app_config = koshi_link::config::build_loaded_app_config(
        &koshi_config::parser::ParsedConfigFile::parse(
            Path::new("koshi.kdl"),
            format!(
                "version 2\nallow-other-users #true\nshared-sessions-dir \"{}\"\n",
                shared_directory_link.display()
            ),
        ),
    );
    let session_id = SessionId::new();

    let attach_error = attach_session(
        runtime_directory.path(),
        None,
        session_id,
        loaded_app_config,
    )
    .expect_err("no endpoint file advertises that session");

    let CliError::SessionNotFound { session_name } = attach_error else {
        panic!("expected SessionNotFound, got {attach_error:?}");
    };
    assert_eq!(session_name, session_id.to_string());
}

/// Dial `home` for the session `session_id` with `shared_sessions_base_directory`
/// and no router, and hand back the error.
#[cfg(unix)]
fn dial_missing_session(
    home: &Home,
    session_id: SessionId,
    shared_sessions_base_directory: &Path,
) -> CliError {
    dial_session(
        home,
        &SessionSelector::SessionId(session_id),
        None,
        TEXT_ONLY_ATTACH_SETTINGS,
        None,
        Some(shared_sessions_base_directory),
        0,
        &[],
        false,
        None,
        false,
        None,
    )
    .err()
    .expect("no session answers")
}

#[cfg(unix)]
#[test]
fn a_dial_of_a_session_of_this_user_reads_only_the_runtime_directory() {
    let runtime_directory = build_test_runtime_directory();
    let (shared_directory_link, _) = build_unreadable_shared_directory(runtime_directory.path());
    let session_id = SessionId::new();

    let dial_error = dial_missing_session(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        session_id,
        &shared_directory_link,
    );

    let CliError::SessionNotFound { session_name } = dial_error else {
        panic!("expected SessionNotFound, got {dial_error:?}");
    };
    assert_eq!(session_name, session_id.to_string());
}

#[cfg(unix)]
#[test]
fn a_dial_of_another_users_session_reads_the_shared_directory() {
    use std::os::unix::fs::MetadataExt;

    let runtime_directory = build_test_runtime_directory();
    let (shared_directory_link, link_read_error) =
        build_unreadable_shared_directory(runtime_directory.path());
    let other_user_id = std::fs::metadata(runtime_directory.path())
        .expect("read the runtime directory")
        .uid()
        + 1;

    let dial_error = dial_missing_session(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: Some(other_user_id),
        },
        SessionId::new(),
        &shared_directory_link,
    );

    let CliError::IpcUnavailable { detail } = dial_error else {
        panic!("expected IpcUnavailable, got {dial_error:?}");
    };
    assert_eq!(
        detail,
        format!(
            "{} could not be read: {link_read_error}",
            shared_directory_link.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn an_owned_target_keeps_its_owner_once_that_users_folder_advertises_it() {
    use std::os::unix::fs::MetadataExt;

    // Every folder a test makes belongs to the user running it. With no
    // runtime directory, that user's id names another user.
    let shared_sessions_base_directory = build_test_runtime_directory();
    let runtime_directory = shared_sessions_base_directory
        .path()
        .join("missing-runtime");
    let folder_owner_user_id = std::fs::metadata(shared_sessions_base_directory.path())
        .expect("read the shared directory")
        .uid();
    let user_directory = shared_sessions_base_directory
        .path()
        .join((folder_owner_user_id + 1).to_string());
    std::fs::create_dir(&user_directory).expect("create a user's folder");
    let session_id = SessionId::new();
    drop(
        std::os::unix::net::UnixListener::bind(user_directory.join(format!("{session_id}.sock")))
            .expect("bind the session socket"),
    );
    let owned_target_text = format!("{folder_owner_user_id}/{session_id}");

    assert_eq!(
        resolve_local_session_target(
            &runtime_directory,
            Some(shared_sessions_base_directory.path()),
            &owned_target_text,
        )
        .expect("the folder advertises the session"),
        (session_id, Some(folder_owner_user_id))
    );
    let lookup_without_shared_directory =
        resolve_local_session_target(&runtime_directory, None, &owned_target_text);
    let Err(CliError::SessionNotFound { session_name }) = lookup_without_shared_directory else {
        panic!("expected SessionNotFound, got {lookup_without_shared_directory:?}");
    };
    assert_eq!(session_name, owned_target_text);
}

/// Bind a socket for `session_id` in a folder of `shared_sessions_base_directory`
/// named for another user, and hand back the user id that owns that folder.
#[cfg(unix)]
fn advertise_session_in_another_users_folder(
    shared_sessions_base_directory: &Path,
    session_id: SessionId,
) -> u32 {
    use std::os::unix::fs::MetadataExt;

    let folder_owner_user_id = std::fs::metadata(shared_sessions_base_directory)
        .expect("read the shared directory")
        .uid();
    let user_directory =
        shared_sessions_base_directory.join((folder_owner_user_id + 1).to_string());
    std::fs::create_dir(&user_directory).expect("create a user's folder");
    drop(
        std::os::unix::net::UnixListener::bind(user_directory.join(format!("{session_id}.sock")))
            .expect("bind the session socket"),
    );
    folder_owner_user_id
}

/// A stand-in router that finds the session `session_id` for every attach
/// lookup.
#[cfg(unix)]
fn serve_router_finding_session(runtime_directory: &Path, session_id: SessionId) {
    serve_stand_in_router(runtime_directory, move |_| {
        RouterResult::Found(koshi_ipc::router::SessionAddress {
            session_id,
            session_name: String::from("quiet-lake"),
            socket_address: String::from("/home/user/session.sock"),
            process_id: 5000,
        })
    });
}

#[cfg(unix)]
#[test]
fn a_name_the_router_finds_in_another_users_folder_carries_that_folders_owner() {
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_base_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    serve_router_finding_session(runtime_directory.path(), session_id);
    let folder_owner_user_id = advertise_session_in_another_users_folder(
        shared_sessions_base_directory.path(),
        session_id,
    );

    assert_eq!(
        resolve_local_session_target(
            runtime_directory.path(),
            Some(shared_sessions_base_directory.path()),
            "quiet-lake",
        )
        .expect("the router finds the session"),
        (session_id, Some(folder_owner_user_id))
    );
}

#[cfg(unix)]
#[test]
fn a_name_the_router_finds_among_this_users_sessions_carries_no_owner() {
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_base_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    serve_router_finding_session(runtime_directory.path(), session_id);
    advertise_session_in_another_users_folder(shared_sessions_base_directory.path(), session_id);
    std::fs::write(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), session_id),
        "",
    )
    .expect("write this user's endpoint file");

    assert_eq!(
        resolve_local_session_target(
            runtime_directory.path(),
            Some(shared_sessions_base_directory.path()),
            "quiet-lake",
        )
        .expect("the router finds the session"),
        (session_id, None)
    );
}

#[test]
fn the_way_back_to_another_users_session_names_its_owner() {
    let session_id = SessionId::new();
    let home = Home::Local {
        runtime_directory: PathBuf::from("/tmp/koshi-test"),
        owner_user_id: Some(1001),
    };

    assert_eq!(
        build_reattach_instructions(&home, session_id),
        format!(
            "Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join 1001/{session_id}`."
        )
    );
}

/// A frame of `mouse_panes`, laid out as full-width horizontal bands between the
/// tabline (row 0) and the hint bar (last row), with the first pane focused.
///
/// Two panes in an 80x24 viewport gives band rows 1..=11 and 12..=22, each with
/// a one-cell border ring, so the second band's top row is the divider the two
/// panes share.
fn build_mouse_frame(mouse_panes: &[MousePane]) -> MouseFrame {
    crate::mouse::tests::build_mouse_frame(
        mouse_panes,
        mouse_panes.first().map(|mouse_pane| mouse_pane.pane_id),
    )
}

/// The row the two bands of a two-pane fixture frame share: the second pane's
/// top border.
fn get_border_divider_point(mouse_layout_frame: &MouseFrame) -> Point {
    Point {
        column: 10,
        row: mouse_layout_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[1]
            .outer_rect
            .origin
            .row
            + 1,
    }
}

/// A wheel tick at `screen_point`.
fn build_mouse_wheel(scroll_direction: ScrollDirection, screen_point: Point) -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Scroll(scroll_direction),
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// A left press at `screen_point`.
fn build_mouse_press(screen_point: Point) -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Press(MouseButton::Left),
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// A left drag to `screen_point`.
fn build_mouse_drag(screen_point: Point) -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Drag(MouseButton::Left),
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// A left release at `screen_point`.
fn build_mouse_release(screen_point: Point) -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Release(MouseButton::Left),
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// One highlight change for `pane_id`, ending at line `row_index`.
fn build_selection_action(pane_id: PaneId, row_index: u64) -> MouseAction {
    MouseAction::Command(Box::new(Command::Visual(VisualCommand::SetSelection(
        SetSelectionArgs {
            pane_id,
            selection: Selection {
                selection_kind: SelectionKind::Character,
                anchor: GridPosition {
                    row_index: 0,
                    column_index: 0,
                },
                cursor: GridPosition {
                    row_index,
                    column_index: 4,
                },
            },
        },
    ))))
}

/// One press handed to `pane_id`'s program, at `column_index`.
fn build_forward_mouse_action(pane_id: PaneId, column_index: u16) -> MouseAction {
    MouseAction::Forward {
        pane_id,
        mouse_kind: MouseKind::Press(MouseButton::Left),
        modifier_flags: BindingModifierFlags::NONE,
        pane_local_cell: Point {
            column: column_index,
            row: 5,
        },
    }
}

/// A live control socket with the two ends a test needs: the client end wrapped
/// in the shape the loop writes through, and the session end the requests are
/// read back off.
///
/// The accept runs on its own thread while this thread connects.
struct TestControlSocket {
    /// The reading half of the client end. Held, not read: this is what the
    /// frame-reader thread owns in the running loop.
    _frame_reader: FrameReader,
    /// The session end: every request the uplink writes is read from here.
    session_connection: Connection,
    /// The client end, numbered from [`FIRST_POST_ATTACH_REQUEST_ID`] exactly as the
    /// loop numbers it.
    uplink: Uplink,
}

/// A mover whose input relay feeds a channel that nothing reads.
fn build_test_session_mover() -> session_move::SessionMover {
    session_move::SessionMover::from_input_relay(
        session_move::InputRelay::start(build_incoming_channel().0),
        session_move::StartedSessionEnds::default(),
    )
}

/// An uplink numbered from [`FIRST_POST_ATTACH_REQUEST_ID`] that queues every
/// request on `request_sender`, and whose writer thread reads as ended at once.
pub(super) fn build_test_uplink(request_sender: mpsc::Sender<IpcRequest>) -> Uplink {
    Uplink {
        uplink_writer: Some(UplinkWriter::from_request_sender(request_sender)),
        registry: ActionRegistry::new(),
        next_request_id: FIRST_POST_ATTACH_REQUEST_ID,
        sent_placement_preview_target: None,
        is_sent_viewer_local_input_mode_on: false,
        sent_viewer_consent: ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        sent_is_terminal_focused: None,
        session_name: SessionId::new().to_string(),
        access_end_watch: AccessEndWatch::default(),
        is_linked: true,
        link_serial: 0,
        transfer_ticket: None,
        remote_link_timeout_ms: 30_000,
        paste_upload: build_test_paste_upload(),
        pane_download: PaneDownload::from_remote_session(None, build_incoming_channel().0),
        forward_job_sender: None,
        forwarded_port_reader: None,
        transfer_ticket_slot: Arc::new(std::sync::Mutex::new(None)),
        incoming_sender: build_incoming_channel().0,
        is_automatic_forwarding_on: false,
        local_echo: LocalEcho::new(false, LocalEchoMode::Auto),
        can_find_pane_links: false,
        session_os_family: OsFamily::Posix,
        waiting_link_click: None,
        session_folder_follow: None,
        session_mover: build_test_session_mover(),
        session_list_link: session_list_link::SessionListLink::default(),
        shared_sessions_base_directory: None,
        replayed_events: VecDeque::new(),
        image_cache: paint::ImageCache::new(),
        untaken_inputs: VecDeque::new(),
        offline_hold: None,
        held_input_typed_at: None,
        lost_input: LostInput::default(),
        answered_input_refusal_count: 0,
        session_clock: SessionClock::default(),
        session_answered_at: None,
        line_check: LineCheck::default(),
        link_check: None,
        server_label: None,
    }
}

/// A [`build_test_uplink`] whose link ended: it holds each input for the next
/// link.
pub(super) fn build_test_uplink_without_link(request_sender: mpsc::Sender<IpcRequest>) -> Uplink {
    let mut uplink = build_test_uplink(request_sender);
    uplink.is_linked = false;
    uplink.start_offline_hold();
    uplink
}

/// Hold `held_inputs` on `uplink` with no link, then send them on a new link to
/// a session that took no input.
fn send_after_rejoin(client: &mut Client, uplink: &mut Uplink, held_inputs: Vec<HeldInput>) {
    uplink.is_linked = false;
    uplink.start_offline_hold();
    for held_input in held_inputs {
        uplink.hold_offline_input(client, held_input);
    }
    uplink.send_untaken_inputs(client, Some(0), MachineUptime::read());
    uplink.is_linked = true;
    uplink.send_offline_hold(client);
}

/// A paste upload with no destination: no paste is classified, and every
/// paste goes up as it is.
fn build_test_paste_upload() -> PasteUpload {
    PasteUpload::from_destination(None, build_incoming_channel().0)
}

fn build_test_control_socket() -> TestControlSocket {
    let (client_connection, session_connection) = connect_test_socket_pair();
    let (frame_reader, frame_writer) = client_connection.split();
    TestControlSocket {
        _frame_reader: frame_reader,
        session_connection,
        uplink: Uplink {
            uplink_writer: Some(spawn_uplink_writer(frame_writer)),
            registry: ActionRegistry::new(),
            next_request_id: FIRST_POST_ATTACH_REQUEST_ID,
            sent_placement_preview_target: None,
            is_sent_viewer_local_input_mode_on: false,
            sent_viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
            sent_is_terminal_focused: None,
            session_name: SessionId::new().to_string(),
            access_end_watch: AccessEndWatch::default(),
            is_linked: true,
            link_serial: 0,
            transfer_ticket: None,
            remote_link_timeout_ms: 30_000,
            paste_upload: build_test_paste_upload(),
            pane_download: PaneDownload::from_remote_session(None, build_incoming_channel().0),
            forward_job_sender: None,
            forwarded_port_reader: None,
            transfer_ticket_slot: Arc::new(std::sync::Mutex::new(None)),
            incoming_sender: build_incoming_channel().0,
            is_automatic_forwarding_on: false,
            local_echo: LocalEcho::new(false, LocalEchoMode::Auto),
            can_find_pane_links: false,
            session_os_family: OsFamily::Posix,
            waiting_link_click: None,
            session_folder_follow: None,
            session_mover: build_test_session_mover(),
            session_list_link: session_list_link::SessionListLink::default(),
            shared_sessions_base_directory: None,
            replayed_events: VecDeque::new(),
            image_cache: paint::ImageCache::new(),
            untaken_inputs: VecDeque::new(),
            offline_hold: None,
            held_input_typed_at: None,
            lost_input: LostInput::default(),
            answered_input_refusal_count: 0,
            session_clock: SessionClock::default(),
            session_answered_at: None,
            line_check: LineCheck::default(),
            link_check: None,
            server_label: None,
        },
    }
}

/// The old link last named a placement target and said `true`. The new
/// connection's Attach named no target and `false`: reports of no target and
/// of `false` send nothing, and a report of `true` sends one request, under the
/// number after the old link's two.
#[test]
fn a_new_connection_starts_from_what_its_attach_named() {
    let (old_request_sender, _old_request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(old_request_sender);
    uplink.send_placement_preview_target(Some(PanePlacementPreviewTarget {
        source_pane_id: PaneId::new(),
        destination_tab_id: TabId::new(),
    }));
    uplink.send_viewer_local_input_mode(true);
    let (request_sender, request_receiver) = mpsc::channel();

    uplink.start_connection(
        UplinkWriter::from_request_sender(request_sender),
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    uplink.send_placement_preview_target(None);
    uplink.send_viewer_local_input_mode(false);
    uplink.send_viewer_local_input_mode(true);

    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID + 2,
            request_kind: IpcRequestKind::SetViewerLocalInputMode {
                is_viewer_local_input_mode_on: true,
            },
        }]
    );
}

/// A connection that ended with a round trip request unanswered: the next one
/// measures its own round trip.
#[test]
fn a_new_connection_measures_its_own_round_trip() {
    let (old_request_sender, _old_request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(old_request_sender);
    uplink.local_echo = LocalEcho::new(true, LocalEchoMode::Auto);
    uplink.send_request(IpcRequestKind::MeasureRoundTrip);
    assert_eq!(
        uplink.local_echo.build_heartbeat_request(),
        IpcRequestKind::Ping
    );
    let (request_sender, _request_receiver) = mpsc::channel();

    uplink.start_connection(
        UplinkWriter::from_request_sender(request_sender),
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );

    assert_eq!(
        uplink.local_echo.build_heartbeat_request(),
        IpcRequestKind::MeasureRoundTrip
    );
}

/// The viewer consent reports all-false, all-true, all-true, then
/// actions-off with notifications on, on a link that last said all-false:
/// two requests go up, for all-true and then for actions-off.
#[test]
fn the_viewer_consent_goes_up_only_when_it_changes() {
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    for viewer_consent in [
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
    ] {
        uplink.send_viewer_consent(viewer_consent);
    }

    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID,
                request_kind: IpcRequestKind::SetViewerConsent {
                    viewer_consent: ViewerConsent {
                        can_server_act_on_viewer: true,
                        should_auto_forward_ports: false,
                        can_server_write_clipboard: true,
                        should_show_system_notifications: true,
                    },
                },
            },
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + 1,
                request_kind: IpcRequestKind::SetViewerConsent {
                    viewer_consent: ViewerConsent {
                        can_server_act_on_viewer: false,
                        should_auto_forward_ports: false,
                        can_server_write_clipboard: true,
                        should_show_system_notifications: true,
                    },
                },
            },
        ]
    );
}

#[test]
fn a_consent_seeded_from_the_attach_sends_only_a_later_change() {
    let (initial_request_sender, _initial_request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(initial_request_sender);
    let (request_sender, request_receiver) = mpsc::channel();
    uplink.start_connection(
        UplinkWriter::from_request_sender(request_sender),
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
    );

    uplink.send_viewer_consent(ViewerConsent {
        can_server_act_on_viewer: true,
        should_auto_forward_ports: false,
        can_server_write_clipboard: true,
        should_show_system_notifications: true,
    });
    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        Vec::<IpcRequest>::new()
    );

    uplink.send_viewer_consent(ViewerConsent {
        can_server_act_on_viewer: false,
        should_auto_forward_ports: false,
        can_server_write_clipboard: true,
        should_show_system_notifications: true,
    });
    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::SetViewerConsent {
                viewer_consent: ViewerConsent {
                    can_server_act_on_viewer: false,
                    should_auto_forward_ports: false,
                    can_server_write_clipboard: true,
                    should_show_system_notifications: true,
                },
            },
        }]
    );
}

/// The terminal focus reports `false`, `false`, `true`, `true`, `false` on a
/// link that reported none send three requests: `false`, `true`, then
/// `false`.
#[test]
fn the_terminal_focus_goes_up_only_when_it_changes() {
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    for is_terminal_focused in [false, false, true, true, false] {
        uplink.send_terminal_focus(is_terminal_focused);
    }

    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID,
                request_kind: IpcRequestKind::TerminalFocus {
                    is_terminal_focused: false,
                },
            },
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + 1,
                request_kind: IpcRequestKind::TerminalFocus {
                    is_terminal_focused: true,
                },
            },
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + 2,
                request_kind: IpcRequestKind::TerminalFocus {
                    is_terminal_focused: false,
                },
            },
        ]
    );
}

/// The old link reported `true`. The new connection has reported no focus,
/// so the same `true` goes up again as its first request.
#[test]
fn a_new_connection_reports_the_terminal_focus_again() {
    let (old_request_sender, _old_request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(old_request_sender);
    uplink.send_terminal_focus(true);
    let (request_sender, request_receiver) = mpsc::channel();

    uplink.start_connection(
        UplinkWriter::from_request_sender(request_sender),
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    uplink.send_terminal_focus(true);

    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID + 1,
            request_kind: IpcRequestKind::TerminalFocus {
                is_terminal_focused: true,
            },
        }]
    );
}

/// The reports `false`, `true`, `true`, `false` on a link whose Attach said
/// `false` send two requests: `true`, then `false`.
#[test]
fn the_viewer_local_input_mode_goes_up_only_when_it_changes() {
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    for is_viewer_local_input_mode_on in [false, true, true, false] {
        uplink.send_viewer_local_input_mode(is_viewer_local_input_mode_on);
    }

    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID,
                request_kind: IpcRequestKind::SetViewerLocalInputMode {
                    is_viewer_local_input_mode_on: true,
                },
            },
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + 1,
                request_kind: IpcRequestKind::SetViewerLocalInputMode {
                    is_viewer_local_input_mode_on: false,
                },
            },
        ]
    );
}

#[test]
fn three_ticks_over_one_pane_fold_to_one_scroll_of_the_summed_lines() {
    let pane_id = PaneId::new();
    let scroll_actions = vec![
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(scroll_actions),
        vec![MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 9,
        }]
    );
}

#[test]
fn ticks_over_two_panes_stay_two_scrolls() {
    let first_pane_id = PaneId::new();
    let second_pane_id = PaneId::new();
    let scroll_actions = vec![
        MouseAction::Scroll {
            pane_id: first_pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        MouseAction::Scroll {
            pane_id: second_pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(scroll_actions.clone()),
        scroll_actions
    );
}

#[test]
fn ticks_in_opposite_directions_stay_two_scrolls() {
    let pane_id = PaneId::new();
    let scroll_actions = vec![
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: false,
            scroll_line_count: 3,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(scroll_actions.clone()),
        scroll_actions
    );
}

#[test]
fn two_alternate_scroll_runs_over_one_pane_sum_their_arrows() {
    let pane_id = PaneId::new();
    let alternate_scroll_actions = vec![
        MouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: false,
            arrow_count: 3,
        },
        MouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: false,
            arrow_count: 5,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(alternate_scroll_actions),
        vec![MouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: false,
            arrow_count: 8,
        }]
    );
}

#[test]
fn two_highlight_changes_for_one_pane_keep_the_newer() {
    let pane_id = PaneId::new();

    assert_eq!(
        coalesce_mouse_actions(vec![
            build_selection_action(pane_id, 12),
            build_selection_action(pane_id, 40)
        ]),
        vec![build_selection_action(pane_id, 40)]
    );
}

#[test]
fn two_highlight_changes_for_two_panes_stay_two_actions() {
    let first_pane_id = PaneId::new();
    let second_pane_id = PaneId::new();
    let selection_actions = vec![
        build_selection_action(first_pane_id, 12),
        build_selection_action(second_pane_id, 40),
    ];

    assert_eq!(
        coalesce_mouse_actions(selection_actions.clone()),
        selection_actions
    );
}

#[test]
fn a_highlight_change_after_a_clear_for_one_pane_stays_a_second_action() {
    let pane_id = PaneId::new();
    let selection_actions = vec![
        MouseAction::Command(Box::new(Command::Visual(VisualCommand::ClearSelection(
            ClearSelectionArgs { pane_id },
        )))),
        build_selection_action(pane_id, 40),
    ];

    assert_eq!(
        coalesce_mouse_actions(selection_actions.clone()),
        selection_actions
    );
}

#[test]
fn a_clear_after_a_highlight_change_for_one_pane_stays_a_second_action() {
    let pane_id = PaneId::new();
    let selection_actions = vec![
        build_selection_action(pane_id, 40),
        MouseAction::Command(Box::new(Command::Visual(VisualCommand::ClearSelection(
            ClearSelectionArgs { pane_id },
        )))),
    ];

    assert_eq!(
        coalesce_mouse_actions(selection_actions.clone()),
        selection_actions
    );
}

#[test]
fn two_border_moves_for_one_pane_and_side_keep_the_newer_and_do_not_sum() {
    let pane_id = PaneId::new();
    let resize_actions = vec![
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 2,
        },
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 5,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(resize_actions),
        vec![MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 5,
        }],
        "each step is measured from the same anchor, so the newest is the whole move"
    );
}

#[test]
fn border_moves_on_two_sides_of_one_pane_stay_two_moves() {
    let pane_id = PaneId::new();
    let resize_actions = vec![
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 2,
        },
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Left,
            resize_step: 1,
            requested_cell_count: 4,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(resize_actions.clone()),
        resize_actions
    );
}

#[test]
fn a_corner_drags_border_moves_fold_to_the_newer_move_of_each_side() {
    let pane_id = PaneId::new();
    let build_border_move =
        |border_side: Direction, requested_cell_count: u16| MouseAction::Resize {
            pane_id,
            border_side,
            resize_step: 1,
            requested_cell_count,
        };

    assert_eq!(
        coalesce_mouse_actions(vec![
            build_border_move(Direction::Right, 3),
            build_border_move(Direction::Down, 2),
            build_border_move(Direction::Right, 5),
            build_border_move(Direction::Down, 4),
        ]),
        vec![
            build_border_move(Direction::Right, 5),
            build_border_move(Direction::Down, 4),
        ]
    );
}

#[test]
fn a_border_move_folds_past_no_move_on_its_own_axis_and_no_move_of_another_pane() {
    let pane_id = PaneId::new();
    let other_pane_id = PaneId::new();
    let build_border_move =
        |moved_pane_id: PaneId, border_side: Direction, requested_cell_count: u16| {
            MouseAction::Resize {
                pane_id: moved_pane_id,
                border_side,
                resize_step: 1,
                requested_cell_count,
            }
        };
    let same_axis_border_moves = vec![
        build_border_move(pane_id, Direction::Right, 3),
        build_border_move(pane_id, Direction::Left, 1),
        build_border_move(pane_id, Direction::Right, 5),
    ];
    let other_pane_border_moves = vec![
        build_border_move(pane_id, Direction::Right, 3),
        build_border_move(other_pane_id, Direction::Down, 1),
        build_border_move(pane_id, Direction::Right, 5),
    ];

    assert_eq!(
        coalesce_mouse_actions(same_axis_border_moves.clone()),
        same_axis_border_moves
    );
    assert_eq!(
        coalesce_mouse_actions(other_pane_border_moves.clone()),
        other_pane_border_moves
    );
}

#[test]
fn two_forwards_are_never_folded() {
    let pane_id = PaneId::new();
    let forwarded_actions = vec![
        build_forward_mouse_action(pane_id, 4),
        build_forward_mouse_action(pane_id, 4),
    ];

    assert_eq!(
        coalesce_mouse_actions(forwarded_actions.clone()),
        forwarded_actions
    );
}

#[test]
fn a_forward_between_two_scrolls_keeps_all_three() {
    let pane_id = PaneId::new();
    let pending_mouse_actions = vec![
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        build_forward_mouse_action(pane_id, 4),
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
    ];

    assert_eq!(
        coalesce_mouse_actions(pending_mouse_actions.clone()),
        pending_mouse_actions,
        "only neighbors fold, so the forward keeps the two scrolls apart"
    );
}

#[test]
fn an_empty_round_takes_no_request_id_and_writes_nothing() {
    let mut control_socket = build_test_control_socket();

    assert_eq!(
        send_mouse_round(&mut control_socket.uplink, Vec::new()),
        None
    );

    // The next request written is the first thing on the wire, and it carries
    // the id the empty round would have taken.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    assert_eq!(sentinel_request_id, FIRST_POST_ATTACH_REQUEST_ID);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn a_round_goes_out_as_one_request_holding_its_actions_in_order() {
    let pane_id = PaneId::new();
    let mut control_socket = build_test_control_socket();
    let mouse_round = vec![
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 9,
        },
        build_forward_mouse_action(pane_id, 4),
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 5,
        },
    ];

    assert_eq!(
        send_mouse_round(&mut control_socket.uplink, mouse_round),
        Some(FIRST_POST_ATTACH_REQUEST_ID)
    );

    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the round");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![
                WireMouseAction::Scroll {
                    pane_id,
                    is_scrolling_up: true,
                    scroll_line_count: 9,
                },
                WireMouseAction::Forward {
                    pane_id,
                    mouse_kind: MouseKind::Press(MouseButton::Left),
                    modifier_flags: BindingModifierFlags::NONE,
                    pane_local_cell: Point { column: 4, row: 5 },
                },
                WireMouseAction::Resize {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    requested_cell_count: 5,
                },
            ]),
        }
    );

    // Nothing follows it: the whole round was one request.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let sentinel_request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        sentinel_request,
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

/// How many full rounds the writer-behind test queues while the session end
/// reads nothing.
///
/// Every round holds [`MAX_PENDING_MOUSE_ACTION_COUNT`] forwarded reports, about
/// 39 kB of frame. 128 rounds come to about 5.0 MB.
const WRITER_STALLED_ROUND_COUNT: u64 = 128;

/// How long the test waits for the queueing to finish before it fails.
const QUEUEING_WATCHDOG_TIMEOUT_DURATION: Duration = Duration::from_secs(60);

/// One round of forwarded reports, each at its own column so the round read
/// back off the wire can be checked report for report.
fn build_full_forwarded_mouse_round(pane_id: PaneId) -> Vec<MouseAction> {
    (0..MAX_PENDING_MOUSE_ACTION_COUNT)
        .map(|column_index| {
            build_forward_mouse_action(
                pane_id,
                u16::try_from(column_index).expect("the cap fits a u16"),
            )
        })
        .collect()
}

/// The same round in its wire spelling.
fn build_full_forwarded_wire_round(pane_id: PaneId) -> Vec<WireMouseAction> {
    (0..MAX_PENDING_MOUSE_ACTION_COUNT)
        .map(|column_index| WireMouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Press(MouseButton::Left),
            modifier_flags: BindingModifierFlags::NONE,
            pane_local_cell: Point {
                column: u16::try_from(column_index).expect("the cap fits a u16"),
                row: 5,
            },
        })
        .collect()
}

#[test]
fn queueing_a_round_returns_while_a_full_socket_holds_the_writer() {
    let pane_id = PaneId::new();
    let TestControlSocket {
        _frame_reader,
        mut session_connection,
        mut uplink,
    } = build_test_control_socket();
    let (queueing_done_sender, queueing_done_receiver) = mpsc::channel();

    // The session end reads nothing until every round is queued. The socket
    // fills, and the writer thread stops inside a write. The rounds are queued
    // on their own thread, which stands in for the loop.
    let queueing_thread = thread::spawn(move || {
        for round_index in 0..WRITER_STALLED_ROUND_COUNT {
            assert_eq!(
                send_mouse_round(&mut uplink, build_full_forwarded_mouse_round(pane_id)),
                Some(FIRST_POST_ATTACH_REQUEST_ID + round_index),
            );
        }
        queueing_done_sender
            .send(())
            .expect("the test is still waiting");
    });
    queueing_done_receiver
        .recv_timeout(QUEUEING_WATCHDOG_TIMEOUT_DURATION)
        .expect("every round was queued while the writer was stuck on the full socket");

    // Reading drains the socket and lets the writer run out. Every round
    // arrives whole and in the order it was queued: the backed-up queue drops
    // no forwarded report, folds none into another, and reorders none.
    for round_index in 0..WRITER_STALLED_ROUND_COUNT {
        let request: IpcRequest = session_connection.recv().expect("read the round");
        assert_eq!(
            request,
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + round_index,
                request_kind: IpcRequestKind::Mouse(build_full_forwarded_wire_round(pane_id)),
            }
        );
    }
    queueing_thread
        .join()
        .expect("the queueing thread finished");
}

/// A viewer holding a border drag three cells past the divider it grabbed, and
/// the frame it decided against. The drag is what a matching `Resized` moves
/// and a stale one leaves alone.
fn build_border_drag_fixture() -> (Client, MouseFrame, Point) {
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(PaneId::new()),
        build_plain_mouse_pane(PaneId::new()),
    ]);
    let grabbed_divider_point = get_border_divider_point(&mouse_frame);
    let pointer_point = Point {
        row: grabbed_divider_point.row + 3,
        ..grabbed_divider_point
    };
    let mut client = build_test_client();
    let current_time = Instant::now();

    client.handle_mouse(
        build_mouse_press(grabbed_divider_point),
        &mouse_frame,
        current_time,
    );
    assert_eq!(
        client.handle_mouse(build_mouse_drag(pointer_point), &mouse_frame, current_time),
        vec![MouseAction::Resize {
            pane_id: mouse_frame.mouse_panes[1].pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 3,
        }],
        "three cells of travel away from the grabbed top border"
    );
    (client, mouse_frame, pointer_point)
}

/// The session's answer to a move of the top border [`build_border_drag_fixture`]
/// grabbed on `pane_id`, `applied_cell_count` cells of it accepted.
fn build_top_border_resize_answer(pane_id: PaneId, applied_cell_count: u16) -> MouseAnswer {
    MouseAnswer::Resized {
        pane_id,
        border_side: Direction::Up,
        resize_step: -1,
        applied_cell_count,
    }
}

/// The record of a move of `pane_id`'s top border, `requested_cell_count` cells inward,
/// written in round `request_id` and not yet answered.
fn build_sent_top_border_move(
    request_id: u64,
    pane_id: PaneId,
    requested_cell_count: u16,
) -> SentBorderMove {
    SentBorderMove {
        request_id,
        pane_id,
        border_side: Direction::Up,
        requested_cell_delta: -i32::from(requested_cell_count),
    }
}

#[test]
fn an_answer_moves_the_drag_anchor_whatever_round_it_came_back_in() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        8,
        vec![build_top_border_resize_answer(
            mouse_frame.mouse_panes[1].pane_id,
            3,
        )],
        &mut pending_mouse_actions,
    );

    assert_eq!(sent_border_moves, Vec::new());
    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(
        client.handle_mouse(
            build_mouse_drag(pointer_point),
            &mouse_frame,
            Instant::now()
        ),
        Vec::new(),
        "the answer names its own border, so the anchor moved to the pointer"
    );
}

#[test]
fn a_resized_forgets_only_the_border_move_its_own_round_wrote() {
    let (mut client, mouse_frame, _pointer_point) = build_border_drag_fixture();
    let pane_id = mouse_frame.mouse_panes[1].pane_id;
    let mut sent_border_moves = vec![
        build_sent_top_border_move(7, pane_id, 3),
        build_sent_top_border_move(8, pane_id, 1),
    ];
    let mut pending_mouse_actions = Vec::new();

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![build_top_border_resize_answer(pane_id, 3)],
        &mut pending_mouse_actions,
    );

    assert_eq!(
        sent_border_moves,
        vec![build_sent_top_border_move(8, pane_id, 1)],
        "round 8's move is still on the wire"
    );
    assert_eq!(
        compute_sent_border_cell_delta(&sent_border_moves, pane_id, Direction::Up),
        -1
    );
}

#[test]
fn an_empty_answer_changes_nothing() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let mut sent_border_moves = vec![build_sent_top_border_move(
        7,
        mouse_frame.mouse_panes[1].pane_id,
        3,
    )];
    let mut pending_mouse_actions = Vec::new();

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        Vec::new(),
        &mut pending_mouse_actions,
    );

    assert_eq!(
        sent_border_moves,
        vec![build_sent_top_border_move(
            7,
            mouse_frame.mouse_panes[1].pane_id,
            3
        )],
        "a round that reported no border move forgets none"
    );
    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(
        client.handle_mouse(
            build_mouse_drag(pointer_point),
            &mouse_frame,
            Instant::now()
        ),
        vec![MouseAction::Resize {
            pane_id: mouse_frame.mouse_panes[1].pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 3,
        }],
        "nothing was reported, so the anchor stayed where it was"
    );
}

/// Send a left press on the statusline's button `[?]`, screen cell
/// `(78, 23)` of the `80x24` frame `mouse_frame`, through one input pass of
/// `client`.
fn press_keybinding_hint_popup_button(client: &mut Client, mouse_frame: &MouseFrame) {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let client_id = client.get_client_id();
    assert_eq!(
        handle_terminal_input_event(
            client,
            &mut uplink,
            &mut cell_size_query,
            Some(mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: crate::mouse::tests::build_left_mouse_press(Point {
                        column: 78,
                        row: 23,
                    }),
                }],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );
}

#[test]
fn a_press_on_the_popup_button_opens_the_popup_during_pane_placement() {
    let pane_id = PaneId::new();
    let mouse_frame =
        crate::mouse::tests::build_one_pane_mouse_frame(build_plain_mouse_pane(pane_id));
    let active_tab_id = mouse_frame.client_snapshot.active_tab_id;
    let mut client = build_test_client();
    client.set_frame_view(
        active_tab_id,
        Some(pane_id),
        Some(pane_id),
        vec![active_tab_id],
    );
    assert!(client.begin_placement_mode());

    press_keybinding_hint_popup_button(&mut client, &mouse_frame);

    assert_eq!(
        client
            .find_shown_keybinding_hint_popup()
            .map(|keybinding_hint_popup| keybinding_hint_popup.first_shown_row_index),
        Some(0)
    );
    assert!(client.is_placement_mode_active());
}

#[test]
fn a_press_on_the_popup_button_opens_the_popup_during_floating_pane_move_mode() {
    let pane_id = PaneId::new();
    let mouse_frame =
        crate::mouse::tests::build_one_pane_mouse_frame(build_plain_mouse_pane(pane_id));
    let mut client = build_test_client();
    let floating_pane_move_mode = PaneMoveMode::FloatingPaneMove(FloatingPaneMoveSelection {
        selected_floating_pane_id: build_floating_pane_id(pane_id),
        draft_top_left_cell: None,
        pending_move_command_id: None,
    });
    client.pane_move_mode = Some(floating_pane_move_mode);

    press_keybinding_hint_popup_button(&mut client, &mouse_frame);

    assert_eq!(
        client
            .find_shown_keybinding_hint_popup()
            .map(|keybinding_hint_popup| keybinding_hint_popup.first_shown_row_index),
        Some(0)
    );
    assert_eq!(client.pane_move_mode, Some(floating_pane_move_mode));
}

#[test]
fn a_click_then_a_key_in_one_pass_reach_the_session_in_that_order() {
    let back_floating_slot_pane_id = PaneId::new();
    let front_floating_slot_pane_id = PaneId::new();
    let mut mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(PaneId::new())]);
    for (floating_slot_pane_id, column) in [
        (back_floating_slot_pane_id, 0),
        (front_floating_slot_pane_id, 40),
    ] {
        mouse_frame
            .session_snapshot
            .floating_panes
            .push(FloatingPane::Shown {
                floating_pane_id: build_floating_pane_id(floating_slot_pane_id),
                pane_id: floating_slot_pane_id,
            });
        mouse_frame
            .session_snapshot
            .floating_pane_slots
            .push(build_one_pane_floating_pane_slot(
                floating_slot_pane_id,
                Rect::from_origin_and_size(
                    Point { column, row: 2 },
                    Size {
                        column_count: 20,
                        row_count: 8,
                    },
                ),
                false,
            ));
        mouse_frame
            .mouse_panes
            .push(build_plain_mouse_pane(floating_slot_pane_id));
    }
    mouse_frame.client_snapshot.focused_pane_id = Some(front_floating_slot_pane_id);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    client.pane_move_mode = Some(PaneMoveMode::FloatingPaneMove(FloatingPaneMoveSelection {
        selected_floating_pane_id: build_floating_pane_id(front_floating_slot_pane_id),
        draft_top_left_cell: None,
        pending_move_command_id: None,
    }));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();
    // Screen `(5, 7)` is pane-area `(5, 6)`, inside the back pane's content.
    let back_pane_content_cell = Point { column: 5, row: 7 };

    // One pass: a click on the back pane, then Tab, then the pass's end.
    for runtime_event in [
        RuntimeEvent::MouseInput {
            client_id,
            mouse_input: build_mouse_press(back_pane_content_cell),
        },
        RuntimeEvent::MouseInput {
            client_id,
            mouse_input: build_mouse_release(back_pane_content_cell),
        },
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Named(NamedKey::Tab),
            )),
        },
    ] {
        assert_eq!(
            handle_terminal_input_event(
                &mut client,
                &mut uplink,
                &mut cell_size_query,
                Some(&mouse_frame),
                None,
                TerminalInput {
                    runtime_events: vec![runtime_event],
                    read_stamp: build_input_read_stamp(Instant::now()),
                },
                &mut sent_border_moves,
                &mut pending_mouse_actions,
            ),
            ControlFlow::Continue(())
        );
    }
    flush_mouse_round(
        &mut uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    assert_eq!(
        request_receiver.try_recv().expect("the click's round"),
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Command(Box::new(
                Command::FocusPane(FocusPaneArgs {
                    focus_target: FocusTarget::Pane(back_floating_slot_pane_id),
                    client_id: None,
                })
            ))]),
        }
    );
    let tab_request = request_receiver.try_recv().expect("the Tab's command");
    assert_eq!(tab_request.request_id, FIRST_POST_ATTACH_REQUEST_ID + 1);
    let IpcRequestKind::SubmitCommand {
        command_envelope: tab_command_envelope,
        ..
    } = tab_request.request_kind
    else {
        panic!("Tab submits a command, got {:?}", tab_request.request_kind);
    };
    assert_eq!(
        tab_command_envelope.command,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(front_floating_slot_pane_id),
            client_id: None,
        })
    );
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    assert_eq!(
        client.pane_move_mode,
        Some(PaneMoveMode::FloatingPaneMove(FloatingPaneMoveSelection {
            selected_floating_pane_id: build_floating_pane_id(front_floating_slot_pane_id),
            draft_top_left_cell: None,
            pending_move_command_id: None,
        }))
    );
}

#[test]
fn held_mouse_actions_leave_before_the_requests_of_a_placement_handle_press() {
    let pane_id = PaneId::new();
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    client.pointer_hover.placement_handle_hover =
        Some(PlacementHandleHover::TiledHandle { pane_id });
    let painted_mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let active_tab_id = painted_mouse_frame.client_snapshot.active_tab_id;
    let mouse_frame = MouseFrame {
        viewer_chrome: client.build_viewer_chrome(
            active_tab_id,
            &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
        ),
        ..painted_mouse_frame
    };
    // The placement handle sits on the pane's top border, at screen `(1, 1)`.
    let handle_cell = Point { column: 1, row: 1 };
    assert_eq!(
        resolve_hit_region(mouse_frame.build_frame_layout(), handle_cell),
        HitRegion::PlacementHandle { pane_id }
    );
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut sent_border_moves = Vec::new();
    // A wheel tick earlier in the same pass.
    let mut pending_mouse_actions = vec![MouseAction::Scroll {
        pane_id,
        is_scrolling_up: true,
        scroll_line_count: 3,
    }];

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: build_mouse_press(handle_cell),
                }],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut sent_border_moves,
            &mut pending_mouse_actions,
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    let request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|ipc_request| ipc_request.request_kind)
        .collect();
    let [scroll_round, IpcRequestKind::SubmitCommand {
        command_envelope: focus_command_envelope,
        ..
    }] = request_kinds.as_slice()
    else {
        panic!("expected a round and a command, got {request_kinds:?}");
    };
    assert_eq!(
        *scroll_round,
        IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        }])
    );
    assert_eq!(
        client.find_placement_preview_target(),
        Some(PanePlacementPreviewTarget {
            source_pane_id: pane_id,
            destination_tab_id: active_tab_id,
        })
    );
    assert_eq!(
        focus_command_envelope.command,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(pane_id),
            client_id: None,
        })
    );
}

/// A wheel tick waits in the pass's mouse round when the terminal reports
/// `CSI I` in the same read. The round goes up first, then the focus report.
#[test]
fn held_mouse_actions_leave_before_a_terminal_focus_report() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = vec![MouseAction::Scroll {
        pane_id,
        is_scrolling_up: true,
        scroll_line_count: 3,
    }];

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::OuterTerminalFocusChanged {
                    client_id,
                    is_terminal_focused: true,
                }],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut sent_border_moves,
            &mut pending_mouse_actions,
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID,
                request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                    pane_id,
                    is_scrolling_up: true,
                    scroll_line_count: 3,
                }]),
            },
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + 1,
                request_kind: IpcRequestKind::TerminalFocus {
                    is_terminal_focused: true,
                },
            },
        ]
    );
}

#[test]
fn a_tick_reaches_the_wire_at_once_with_rounds_already_out() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let screen_point = get_content_cell(&mouse_frame, 0);
    let mut client = build_test_client();
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();

    // Four ticks, one per pass of the loop, none of them answered. Every pass
    // writes what it decided, so four rounds are on the wire unanswered.
    for round_index in 0..4u64 {
        handle_mouse_event(
            &mut client,
            &mouse_frame,
            build_mouse_wheel(ScrollDirection::Up, screen_point),
            Instant::now(),
            &mut pending_mouse_actions,
        );
        flush_mouse_round(
            &mut control_socket.uplink,
            &mut sent_border_moves,
            &mut pending_mouse_actions,
        );
        assert_eq!(
            pending_mouse_actions,
            Vec::new(),
            "the pass that decided it wrote it"
        );
        let request: IpcRequest = control_socket
            .session_connection
            .recv()
            .expect("read the round");
        assert_eq!(
            request,
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + round_index,
                request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                    pane_id,
                    is_scrolling_up: true,
                    scroll_line_count: 3,
                }]),
            }
        );
    }

    // A fifth tick with those four still unanswered. It is written before the
    // sentinel that follows it, so it is the first request read off the wire.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_wheel(ScrollDirection::Up, screen_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);

    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the fifth round");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID + 4,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                pane_id,
                is_scrolling_up: true,
                scroll_line_count: 3,
            }]),
        },
        "four unanswered rounds held the fifth tick back by nothing"
    );
    let sentinel_request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        sentinel_request,
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
    assert_eq!(sent_border_moves, Vec::new(), "no border move was written");
}

#[test]
fn ten_ticks_in_one_pass_leave_as_one_scroll_of_the_summed_lines() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let screen_point = get_content_cell(&mouse_frame, 0);
    let mut client = build_test_client();
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();

    // A burst of ten ticks read out of the channel as one batch, so all ten are
    // decided before the pass writes. No clock is read anywhere here.
    for _ in 0..10 {
        handle_mouse_event(
            &mut client,
            &mouse_frame,
            build_mouse_wheel(ScrollDirection::Up, screen_point),
            Instant::now(),
            &mut pending_mouse_actions,
        );
    }
    assert_eq!(
        pending_mouse_actions,
        vec![
            MouseAction::Scroll {
                pane_id,
                is_scrolling_up: true,
                scroll_line_count: 3,
            };
            10
        ],
        "one three-line scroll per tick, none written yet"
    );

    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the folded burst");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                pane_id,
                is_scrolling_up: true,
                scroll_line_count: 30,
            }]),
        },
        "ten ticks of three lines each, as one scroll of thirty"
    );

    // Nothing follows it: the whole burst was one request.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let sentinel_request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        sentinel_request,
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn a_run_of_drag_moves_in_one_pass_leaves_as_the_newest_highlight() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();

    // The press arrives in a pass of its own and goes out as its own round, so
    // the drag moves below are the only thing the next pass holds.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_press(get_content_cell(&mouse_frame, 0)),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the press");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Command(Box::new(
                Command::Visual(VisualCommand::ClearSelection(ClearSelectionArgs {
                    pane_id
                }))
            ))]),
        }
    );

    // Three drag moves arriving together in the next pass. The pane's content
    // starts at screen cell (1, 2) and shows line 0 on its top row, so the
    // pointer at (20, 12) names line 10, column 19.
    for screen_point in [
        Point { column: 5, row: 5 },
        Point { column: 9, row: 8 },
        Point {
            column: 20,
            row: 12,
        },
    ] {
        handle_mouse_event(
            &mut client,
            &mouse_frame,
            build_mouse_drag(screen_point),
            Instant::now(),
            &mut pending_mouse_actions,
        );
    }
    assert_eq!(
        pending_mouse_actions,
        [
            GridPosition {
                row_index: 3,
                column_index: 4
            },
            GridPosition {
                row_index: 6,
                column_index: 8
            },
            GridPosition {
                row_index: 10,
                column_index: 19
            },
        ]
        .map(
            |cursor| MouseAction::Command(Box::new(Command::Visual(VisualCommand::SetSelection(
                SetSelectionArgs {
                    pane_id,
                    selection: Selection {
                        selection_kind: SelectionKind::Character,
                        anchor: GridPosition {
                            row_index: 1,
                            column_index: 1
                        },
                        cursor,
                    },
                }
            ))))
        )
        .to_vec(),
        "one whole highlight per move, none written yet"
    );

    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the folded run");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID + 1,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Command(Box::new(
                Command::Visual(VisualCommand::SetSelection(SetSelectionArgs {
                    pane_id,
                    selection: Selection {
                        selection_kind: SelectionKind::Character,
                        anchor: GridPosition { row_index: 1, column_index: 1 },
                        cursor: GridPosition { row_index: 10, column_index: 19 },
                    },
                }))
            ))]),
        },
        "the anchor is the press and the cursor is the last move, with nothing of the two before it"
    );

    // Nothing follows it: the whole run was one request.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let sentinel_request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        sentinel_request,
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn every_report_in_one_pass_leaves_as_its_own_forward_in_order() {
    let plain_pane_id = PaneId::new();
    let watched_pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(plain_pane_id),
        MousePane {
            mouse_tracking: MouseTracking::Normal,
            ..build_plain_mouse_pane(watched_pane_id)
        },
    ]);
    let watched_pane_point = get_content_cell(&mouse_frame, 1);
    let mut client = build_test_client();
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();

    // Five ticks on the pane whose program reads the mouse, arriving together in
    // one pass. The first two are the same tick twice: the pair a fold would
    // join.
    let forwarded_mouse_inputs = [
        build_mouse_wheel(ScrollDirection::Up, watched_pane_point),
        build_mouse_wheel(ScrollDirection::Up, watched_pane_point),
        build_mouse_wheel(ScrollDirection::Down, watched_pane_point),
        build_mouse_wheel(
            ScrollDirection::Up,
            Point {
                column: watched_pane_point.column + 1,
                ..watched_pane_point
            },
        ),
        build_mouse_wheel(
            ScrollDirection::Up,
            Point {
                row: watched_pane_point.row + 1,
                ..watched_pane_point
            },
        ),
    ];
    for mouse_input in forwarded_mouse_inputs {
        handle_mouse_event(
            &mut client,
            &mouse_frame,
            mouse_input,
            Instant::now(),
            &mut pending_mouse_actions,
        );
    }

    // The watched pane's content starts at screen (1, 13), so the watched
    // point (2, 14) is the pane's cell (1, 1).
    let forwarded_pane_local_cells = [
        Point { column: 1, row: 1 },
        Point { column: 1, row: 1 },
        Point { column: 1, row: 1 },
        Point { column: 2, row: 1 },
        Point { column: 1, row: 2 },
    ];
    let forwarded_actions: Vec<MouseAction> = forwarded_mouse_inputs
        .iter()
        .zip(forwarded_pane_local_cells)
        .map(|(mouse_input, pane_local_cell)| MouseAction::Forward {
            pane_id: watched_pane_id,
            mouse_kind: mouse_input.mouse_kind,
            modifier_flags: mouse_input.modifier_flags,
            pane_local_cell,
        })
        .collect();
    assert_eq!(
        pending_mouse_actions, forwarded_actions,
        "one report per tick, none written yet"
    );

    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the round of reports");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(
                forwarded_mouse_inputs
                    .iter()
                    .zip(forwarded_pane_local_cells)
                    .map(|(mouse_input, pane_local_cell)| WireMouseAction::Forward {
                        pane_id: watched_pane_id,
                        mouse_kind: mouse_input.mouse_kind,
                        modifier_flags: mouse_input.modifier_flags,
                        pane_local_cell,
                    })
                    .collect(),
            ),
        },
        "five reports in, five reports out, in the order they happened"
    );

    // Nothing follows it: the five reports were one request.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let sentinel_request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        sentinel_request,
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn the_pile_stops_at_the_cap_and_keeps_every_forwarded_report() {
    let plain_pane_id = PaneId::new();
    let watched_pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(plain_pane_id),
        MousePane {
            mouse_tracking: MouseTracking::Normal,
            ..build_plain_mouse_pane(watched_pane_id)
        },
    ]);
    let plain_pane_point = get_content_cell(&mouse_frame, 0);
    let watched_pane_point = get_content_cell(&mouse_frame, 1);
    let mut client = build_test_client();
    let mut pending_mouse_actions = Vec::new();
    let mut forwarded_actions = Vec::new();

    // One pass holding more ticks than the cap. Ticks in alternating directions
    // never fold, so each one adds an action. Every hundredth lands on the pane
    // whose program reads the mouse, at its own column, and goes up as a report
    // instead of a scroll.
    for tick_index in 0..MAX_PENDING_MOUSE_ACTION_COUNT + 300 {
        let scroll_direction = if tick_index % 2 == 0 {
            ScrollDirection::Up
        } else {
            ScrollDirection::Down
        };
        if tick_index % 100 == 0 {
            let screen_point = Point {
                column: watched_pane_point.column
                    + u16::try_from(tick_index / 100).expect("a handful of reports"),
                row: watched_pane_point.row,
            };
            let wheel_mouse_input = build_mouse_wheel(scroll_direction, screen_point);
            handle_mouse_event(
                &mut client,
                &mouse_frame,
                wheel_mouse_input,
                Instant::now(),
                &mut pending_mouse_actions,
            );
            forwarded_actions.push(MouseAction::Forward {
                pane_id: watched_pane_id,
                mouse_kind: wheel_mouse_input.mouse_kind,
                modifier_flags: BindingModifierFlags::NONE,
                pane_local_cell: Point {
                    column: 1 + u16::try_from(tick_index / 100).expect("a handful of reports"),
                    row: 1,
                },
            });
        } else {
            handle_mouse_event(
                &mut client,
                &mouse_frame,
                build_mouse_wheel(scroll_direction, plain_pane_point),
                Instant::now(),
                &mut pending_mouse_actions,
            );
        }
    }

    assert_eq!(
        pending_mouse_actions.len(),
        MAX_PENDING_MOUSE_ACTION_COUNT,
        "the pile stopped at the cap"
    );
    assert_eq!(
        forwarded_actions.len(),
        6,
        "six ticks landed on the watched pane"
    );
    let retained_forwarded_actions: Vec<MouseAction> = pending_mouse_actions
        .iter()
        .filter(|mouse_action| forwarded_actions.contains(mouse_action))
        .cloned()
        .collect();
    assert_eq!(
        retained_forwarded_actions, forwarded_actions,
        "every forwarded report is still in the pile, in the order it happened"
    );
}

#[test]
fn a_border_move_decided_before_the_answer_asks_only_for_what_the_answer_left() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let further_pointer_point = Point {
        row: pointer_point.row + 1,
        ..pointer_point
    };
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = vec![build_sent_top_border_move(
        7,
        mouse_frame.mouse_panes[1].pane_id,
        3,
    )];
    let mut pending_mouse_actions = Vec::new();

    // One more cell of travel while round 7 is out. It is measured from the
    // drag anchor, which no answer has moved yet, so it names all four cells.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(further_pointer_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(
        pending_mouse_actions,
        vec![MouseAction::Resize {
            pane_id: mouse_frame.mouse_panes[1].pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 4,
        }]
    );

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![build_top_border_resize_answer(
            mouse_frame.mouse_panes[1].pane_id,
            3,
        )],
        &mut pending_mouse_actions,
    );
    assert_eq!(
        sent_border_moves,
        Vec::new(),
        "round 7 is answered and forgotten"
    );
    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    // Three of the four cells are already travelled, so the round that goes out
    // asks for the one the pointer is still ahead by.
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the next round");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Resize {
                pane_id: mouse_frame.mouse_panes[1].pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                requested_cell_count: 1,
            }]),
        }
    );
}

#[test]
fn a_border_move_the_answer_covered_whole_leaves_nothing_to_send() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let further_pointer_point = Point {
        row: pointer_point.row + 1,
        ..pointer_point
    };
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = vec![build_sent_top_border_move(
        7,
        mouse_frame.mouse_panes[1].pane_id,
        3,
    )];
    let mut pending_mouse_actions = Vec::new();

    // The pointer goes one cell further and comes straight back, so the newest
    // buffered move names exactly the three cells round 7 asked for.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(further_pointer_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(pointer_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![build_top_border_resize_answer(
            mouse_frame.mouse_panes[1].pane_id,
            3,
        )],
        &mut pending_mouse_actions,
    );
    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    assert_eq!(sent_border_moves, Vec::new(), "nothing was left to ask for");
    assert_eq!(pending_mouse_actions, Vec::new());
    // Nothing reached the wire: the sentinel is the first request read.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the sentinel");
    assert_eq!(
        request,
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn an_answer_that_lands_while_the_pointer_is_still_moves_the_drag_anchor() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let pane_id = mouse_frame.mouse_panes[1].pane_id;
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = vec![build_sent_top_border_move(7, pane_id, 3)];
    let mut pending_mouse_actions = Vec::new();

    // A fourth cell of travel while round 7 is out, then round 7's answer: the
    // anchor takes the three cells the session moved and the one cell left over
    // goes out as the next round.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point {
            row: pointer_point.row + 1,
            ..pointer_point
        }),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![build_top_border_resize_answer(
            mouse_frame.mouse_panes[1].pane_id,
            3,
        )],
        &mut pending_mouse_actions,
    );
    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the second round");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Resize {
                pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                requested_cell_count: 1,
            }]),
        }
    );

    // The user pauses: the second round is answered with no drag event between
    // the flush and the answer, so nothing but the answer can move the anchor.
    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        FIRST_POST_ATTACH_REQUEST_ID,
        vec![build_top_border_resize_answer(
            mouse_frame.mouse_panes[1].pane_id,
            1,
        )],
        &mut pending_mouse_actions,
    );
    assert_eq!(sent_border_moves, Vec::new());
    assert_eq!(pending_mouse_actions, Vec::new());

    // One more cell of travel past the border it moved: the anchor sits on the
    // border's real row, so one cell of pointer travel asks for one cell.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point {
            row: pointer_point.row + 2,
            ..pointer_point
        }),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(
        pending_mouse_actions,
        vec![MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 1,
        }]
    );
}

#[test]
fn two_border_moves_in_one_round_each_land_on_their_own_border() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let grabbed_pane_id = mouse_frame.mouse_panes[1].pane_id;
    let other_pane_id = mouse_frame.mouse_panes[0].pane_id;
    let further_pointer_point = Point {
        row: pointer_point.row + 1,
        ..pointer_point
    };
    let mut sent_border_moves = vec![
        build_sent_top_border_move(7, grabbed_pane_id, 3),
        SentBorderMove {
            request_id: 7,
            pane_id: other_pane_id,
            border_side: Direction::Left,
            requested_cell_delta: 6,
        },
    ];
    // A move of another pane's left border, buffered before round 7 went out.
    let mut pending_mouse_actions = vec![MouseAction::Resize {
        pane_id: other_pane_id,
        border_side: Direction::Left,
        resize_step: 1,
        requested_cell_count: 6,
    }];

    // One more cell of travel on the grabbed border, so the pile holds one move
    // per border.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(further_pointer_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![
            build_top_border_resize_answer(grabbed_pane_id, 3),
            MouseAnswer::Resized {
                pane_id: other_pane_id,
                border_side: Direction::Left,
                resize_step: 1,
                applied_cell_count: 1,
            },
        ],
        &mut pending_mouse_actions,
    );

    assert_eq!(
        sent_border_moves,
        Vec::new(),
        "both of round 7's moves are answered"
    );
    assert_eq!(
        pending_mouse_actions,
        vec![
            MouseAction::Resize {
                pane_id: other_pane_id,
                border_side: Direction::Left,
                resize_step: 1,
                requested_cell_count: 5,
            },
            MouseAction::Resize {
                pane_id: grabbed_pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                requested_cell_count: 1,
            },
        ],
        "each buffered move lost only the cells its own border's answer took"
    );
    assert_eq!(
        client.handle_mouse(
            build_mouse_drag(further_pointer_point),
            &mouse_frame,
            Instant::now()
        ),
        vec![MouseAction::Resize {
            pane_id: grabbed_pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 1,
        }],
        "the anchor took the three cells of the grabbed border's own answer, and no more"
    );
}

#[test]
fn two_moves_of_one_border_in_one_round_travel_the_newest_distance() {
    let pane_id = PaneId::new();
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = Vec::new();
    // A wheel tick between two moves of one border keeps them apart through the
    // fold. Both measure the whole travel from the same drag anchor: three cells
    // out, then five.
    let mut pending_mouse_actions = vec![
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 3,
        },
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        MouseAction::Resize {
            pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 5,
        },
    ];

    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the round");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![
                WireMouseAction::Resize {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    requested_cell_count: 3,
                },
                WireMouseAction::Scroll {
                    pane_id,
                    is_scrolling_up: true,
                    scroll_line_count: 3,
                },
                WireMouseAction::Resize {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    requested_cell_count: 2,
                },
            ]),
        },
        "the session travels each move in turn, so the second asks for the two cells the first left"
    );
    assert_eq!(
        sent_border_moves,
        vec![
            build_sent_top_border_move(FIRST_POST_ATTACH_REQUEST_ID, pane_id, 3),
            build_sent_top_border_move(FIRST_POST_ATTACH_REQUEST_ID, pane_id, 2),
        ],
        "five cells of border travel recorded for the round, not eight"
    );
}

#[test]
fn an_answer_for_a_border_drag_that_already_ended_changes_nothing() {
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(PaneId::new()),
        build_plain_mouse_pane(PaneId::new()),
        build_plain_mouse_pane(PaneId::new()),
    ]);
    let first_pane_id = mouse_frame.mouse_panes[1].pane_id;
    let second_pane_id = mouse_frame.mouse_panes[2].pane_id;
    let upper_divider_point = Point {
        column: 10,
        row: mouse_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[1]
            .outer_rect
            .origin
            .row
            + 1,
    };
    let lower_divider_point = Point {
        column: 10,
        row: mouse_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[2]
            .outer_rect
            .origin
            .row
            + 1,
    };
    let held_pointer_point = Point {
        row: lower_divider_point.row + 1,
        ..lower_divider_point
    };
    let mut client = build_test_client();
    let current_time = Instant::now();
    let mut sent_border_moves = vec![build_sent_top_border_move(7, first_pane_id, 3)];
    let mut pending_mouse_actions = Vec::new();

    // Round 7 asks for three cells of the upper divider.
    client.handle_mouse(
        build_mouse_press(upper_divider_point),
        &mouse_frame,
        current_time,
    );
    assert_eq!(
        client.handle_mouse(
            build_mouse_drag(Point {
                row: upper_divider_point.row + 3,
                ..upper_divider_point
            }),
            &mouse_frame,
            current_time
        ),
        vec![MouseAction::Resize {
            pane_id: first_pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 3,
        }]
    );

    // The user lets go and grabs the lower divider instead, all while round 7
    // is still out.
    assert_eq!(
        client.handle_mouse(
            build_mouse_release(Point {
                row: upper_divider_point.row + 3,
                ..upper_divider_point
            }),
            &mouse_frame,
            current_time
        ),
        Vec::new()
    );
    client.handle_mouse(
        build_mouse_press(lower_divider_point),
        &mouse_frame,
        current_time,
    );
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(held_pointer_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(
        pending_mouse_actions,
        vec![MouseAction::Resize {
            pane_id: second_pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 1,
        }]
    );

    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![build_top_border_resize_answer(first_pane_id, 3)],
        &mut pending_mouse_actions,
    );

    assert_eq!(
        sent_border_moves,
        Vec::new(),
        "round 7's move is answered and forgotten"
    );
    assert_eq!(
        pending_mouse_actions,
        vec![MouseAction::Resize {
            pane_id: second_pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 1,
        }],
        "the buffered move is for the other border, so the answer left it alone"
    );
    assert_eq!(
        client.handle_mouse(
            build_mouse_drag(held_pointer_point),
            &mouse_frame,
            Instant::now()
        ),
        vec![MouseAction::Resize {
            pane_id: second_pane_id,
            border_side: Direction::Up,
            resize_step: -1,
            requested_cell_count: 1,
        }],
        "the new drag's anchor never moved, so the same pointer still asks for one cell"
    );
}

#[test]
fn border_moves_written_back_to_back_ask_only_for_the_cells_no_round_asked_yet() {
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(PaneId::new()),
        build_plain_mouse_pane(PaneId::new()),
    ]);
    let pane_id = mouse_frame.mouse_panes[1].pane_id;
    let grabbed_divider_point = get_border_divider_point(&mouse_frame);
    let mut client = build_test_client();
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();

    client.handle_mouse(
        build_mouse_press(grabbed_divider_point),
        &mouse_frame,
        Instant::now(),
    );

    // The pointer walks three cells down, one cell per pass, with none of the
    // rounds answered. Each move names its whole distance from the drag anchor —
    // 1, then 2, then 3 — and each round asks for the one cell the rounds
    // already on the wire did not.
    for travelled_cell_count in 1..=3u16 {
        handle_mouse_event(
            &mut client,
            &mouse_frame,
            build_mouse_drag(Point {
                row: grabbed_divider_point.row + travelled_cell_count,
                ..grabbed_divider_point
            }),
            Instant::now(),
            &mut pending_mouse_actions,
        );
        assert_eq!(
            pending_mouse_actions,
            vec![MouseAction::Resize {
                pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                requested_cell_count: travelled_cell_count,
            }],
            "the anchor has not moved, so the whole distance is named again"
        );
        flush_mouse_round(
            &mut control_socket.uplink,
            &mut sent_border_moves,
            &mut pending_mouse_actions,
        );
        let request: IpcRequest = control_socket
            .session_connection
            .recv()
            .expect("read the round");
        assert_eq!(
            request,
            IpcRequest {
                request_id: FIRST_POST_ATTACH_REQUEST_ID + u64::from(travelled_cell_count) - 1,
                request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Resize {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    requested_cell_count: 1,
                }]),
            }
        );
    }
    assert_eq!(
        compute_sent_border_cell_delta(&sent_border_moves, pane_id, Direction::Up),
        -3,
        "three cells asked for over three rounds, one each"
    );

    // The three answers come back, each taking its own round's cell off.
    for round_index in 0..3u64 {
        apply_mouse_answers(
            &mut client,
            &mouse_frame,
            &mut sent_border_moves,
            FIRST_POST_ATTACH_REQUEST_ID + round_index,
            vec![build_top_border_resize_answer(pane_id, 1)],
            &mut pending_mouse_actions,
        );
    }

    assert_eq!(sent_border_moves, Vec::new());
    assert_eq!(
        client.handle_mouse(
            build_mouse_drag(Point {
                row: grabbed_divider_point.row + 3,
                ..grabbed_divider_point
            }),
            &mouse_frame,
            Instant::now()
        ),
        Vec::new(),
        "the anchor took all three cells, so the still pointer asks for nothing"
    );
}

#[test]
fn a_border_move_the_session_refused_stops_coming_off_the_next_one() {
    let (mut client, mouse_frame, pointer_point) = build_border_drag_fixture();
    let pane_id = mouse_frame.mouse_panes[1].pane_id;
    let mut control_socket = build_test_control_socket();
    let mut sent_border_moves = vec![build_sent_top_border_move(7, pane_id, 3)];
    let mut pending_mouse_actions = Vec::new();

    // Round 7 asked for three cells and the session took none: the border is
    // against a wall. The anchor stays put and the sent move is forgotten: the
    // pointer's next move asks for its whole distance again.
    apply_mouse_answers(
        &mut client,
        &mouse_frame,
        &mut sent_border_moves,
        7,
        vec![build_top_border_resize_answer(pane_id, 0)],
        &mut pending_mouse_actions,
    );
    assert_eq!(sent_border_moves, Vec::new());

    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(pointer_point),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    flush_mouse_round(
        &mut control_socket.uplink,
        &mut sent_border_moves,
        &mut pending_mouse_actions,
    );

    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the next round");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Resize {
                pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                requested_cell_count: 3,
            }]),
        },
        "none of the three cells moved, so all three are asked for again"
    );
}

#[test]
fn a_key_press_closes_the_chip_tooltip_and_still_goes_up_the_connection_whole() {
    let mut client = build_test_client();
    client.pointer_hover.tooltip_hover = Some(koshi_renderer::TooltipHover::ClientChip(
        ClientChipHover::TabStrip {
            target: ClientChipHoverTarget::ViewerClient,
            row_index: 0,
            start_column: 54,
        },
    ));
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    let key_input = crate::tests::build_key_input_for_chord(KeyChord::from_parts(
        BindingModifierFlags::NONE,
        Key::Char('a'),
    ));

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: key_input.clone(),
        },
        Instant::now(),
    );

    assert_eq!(client.pointer_hover.tooltip_hover, None);
    assert!(client.is_tooltip_closed_until_mouse_event);
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the key");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Keyboard {
                key_inputs: vec![key_input],
                painted_input_pane_moved_by_others_count: 0,
            },
        }
    );
}

#[test]
fn a_key_the_keymap_does_not_bind_goes_up_the_connection_whole() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Char('a'),
            )),
        },
        Instant::now(),
    );

    // The sentinel goes out behind the key. A key that was never sent reads
    // back as the sentinel.
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the key");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(
                    KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('a'),)
                )],
                painted_input_pane_moved_by_others_count: 0,
            },
        }
    );
}

/// The release the outer terminal reports for one chord.
fn build_key_release_for_chord(key_chord: KeyChord) -> KeyInput {
    KeyInput {
        key_event_kind: KeyEventKind::Release,
        ..crate::tests::build_key_input_for_chord(key_chord)
    }
}

#[test]
fn a_key_release_goes_up_the_connection_and_leaves_an_open_sequence_open() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    // `<C-p>` is the default pane prefix: it binds nothing on its own, opens a
    // sequence, and holds the keyboard.
    let sequence_opener_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(sequence_opener_chord),
        },
        Instant::now(),
    );
    let chords_after_opener = client
        .get_pending_key_sequence()
        .expect("the opener left a sequence open")
        .list_chords()
        .to_vec();

    let released_key_input = build_key_release_for_chord(sequence_opener_chord);
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: released_key_input.clone(),
        },
        Instant::now(),
    );

    assert_eq!(
        client
            .get_pending_key_sequence()
            .expect("the sequence is still open")
            .list_chords(),
        chords_after_opener,
        "the release advanced no sequence"
    );

    // The opener was held: the release is the first thing this connection
    // carries. The sentinel goes out behind it.
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the release");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Keyboard {
                key_inputs: vec![released_key_input],
                painted_input_pane_moved_by_others_count: 0,
            },
        }
    );
}

#[test]
fn a_key_no_binding_can_name_goes_up_the_connection_whole() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    // Left Shift reports as codepoint 57441 and has no chord form at all.
    let left_shift_key_input = KeyInput {
        key: KeyIdentity::Codepoint(57441),
        key_event_kind: KeyEventKind::Press,
        shifted_key: None,
        base_layout_key: None,
        associated_text: String::new(),
        modifier_flags: KeyModifierFlags::SHIFT,
        input_sequence: None,
    };

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: left_shift_key_input.clone(),
        },
        Instant::now(),
    );

    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the key");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Keyboard {
                key_inputs: vec![left_shift_key_input],
                painted_input_pane_moved_by_others_count: 0,
            },
        }
    );
}

#[test]
fn a_text_only_event_goes_up_the_connection_whole() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    // A terminal that reports text with no key sends codepoint 0, and no
    // keybinding can name it.
    let text_only_key_input = KeyInput {
        key: KeyIdentity::Codepoint(TEXT_ONLY_KEY_CODEPOINT),
        key_event_kind: KeyEventKind::Press,
        shifted_key: None,
        base_layout_key: None,
        associated_text: "é".to_string(),
        modifier_flags: KeyModifierFlags::NONE,
        input_sequence: None,
    };

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: text_only_key_input.clone(),
        },
        Instant::now(),
    );

    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the text-only event");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Keyboard {
                key_inputs: vec![text_only_key_input],
                painted_input_pane_moved_by_others_count: 0,
            },
        }
    );
}

#[test]
fn a_key_release_leaves_this_viewers_selection_gesture_running() {
    // The press that typed into the pane already ended the gesture. A release
    // arriving after a fresh press leaves the next gesture running.
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    let mut pending_mouse_actions = Vec::new();

    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_press(get_content_cell(&mouse_frame, 0)),
        Instant::now(),
        &mut pending_mouse_actions,
    );

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: build_key_release_for_chord(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Char('a'),
            )),
        },
        Instant::now(),
    );

    pending_mouse_actions.clear();
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point { column: 9, row: 8 }),
        Instant::now(),
        &mut pending_mouse_actions,
    );

    assert_eq!(
        pending_mouse_actions
            .last()
            .expect("the drag extended the gesture"),
        &MouseAction::Command(Box::new(Command::Visual(VisualCommand::SetSelection(
            SetSelectionArgs {
                pane_id,
                selection: Selection {
                    selection_kind: SelectionKind::Character,
                    anchor: GridPosition {
                        row_index: 1,
                        column_index: 1
                    },
                    cursor: GridPosition {
                        row_index: 6,
                        column_index: 8
                    },
                },
            }
        ))))
    );
}

#[test]
fn a_key_the_pane_gets_ends_this_viewers_selection_gesture() {
    // The key goes to the program, and the highlight gesture over it ends. The
    // highlight it already made stands; only the drag ends.
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    let mut pending_mouse_actions = Vec::new();

    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_press(get_content_cell(&mouse_frame, 0)),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point { column: 9, row: 8 }),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(
        pending_mouse_actions
            .last()
            .expect("the drag decided something"),
        &MouseAction::Command(Box::new(Command::Visual(VisualCommand::SetSelection(
            SetSelectionArgs {
                pane_id,
                selection: Selection {
                    selection_kind: SelectionKind::Character,
                    anchor: GridPosition {
                        row_index: 1,
                        column_index: 1
                    },
                    cursor: GridPosition {
                        row_index: 6,
                        column_index: 8
                    },
                },
            }
        ))))
    );

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Char('a'),
            )),
        },
        Instant::now(),
    );

    // The same move again, with no gesture left to extend.
    pending_mouse_actions.clear();
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point {
            column: 20,
            row: 12,
        }),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(pending_mouse_actions, Vec::new());
}

#[test]
fn a_terminal_resize_moves_the_viewers_own_size_and_tells_the_session() {
    // The resize moves the viewer's own size and reports the new size to the
    // session.
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    let resized_viewport_size = Size {
        column_count: 132,
        row_count: 43,
    };
    assert_eq!(client.get_viewport_size(), TEST_VIEWPORT_SIZE);
    let measured_cell_size = koshi_core::geometry::PixelCellSize::from_pixel_dimensions(10, 20)
        .expect("positive cell dimensions");

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::Resize {
            client_id,
            viewport_size: resized_viewport_size,
            pane_area: None,
            can_pan_panes: false,
            cell_size: Some(measured_cell_size),
        },
        Instant::now(),
    );

    assert_eq!(
        client.get_viewport_size(),
        resized_viewport_size,
        "the viewer's own copy moved"
    );
    // The sentinel goes out behind the report. A report that was never sent
    // reads back as the sentinel.
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the resize");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Resize {
                viewport_size: resized_viewport_size,
                pane_area: Some(compute_core_pane_area(resized_viewport_size)),
                can_pan_panes: false,
                cell_size: Some(measured_cell_size),
            },
        }
    );
}

#[test]
fn a_terminal_resize_reports_its_measured_cell_size() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, true, false);
    let measured_cell_size = koshi_core::geometry::PixelCellSize::from_pixel_dimensions(10, 20)
        .expect("positive cell dimensions");

    assert_eq!(
        process_runtime_input_with_cell_size(
            &mut client,
            &mut control_socket.uplink,
            &mut cell_size_query,
            None,
            RuntimeEvent::Resize {
                client_id,
                viewport_size: Size {
                    column_count: 100,
                    row_count: 40,
                },
                pane_area: None,
                can_pan_panes: false,
                cell_size: Some(measured_cell_size),
            },
            build_input_read_stamp(Instant::now()),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );

    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the resize");
    let IpcRequestKind::Resize { cell_size, .. } = request.request_kind else {
        panic!("expected a Resize, got {:?}", request.request_kind);
    };
    assert_eq!(cell_size, Some(measured_cell_size));
}

#[test]
fn a_paste_goes_up_the_connection_as_the_text_the_terminal_delivered() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("hello\nworld"),
        },
        Instant::now(),
    );

    // The sentinel goes out behind the paste. A paste that was never sent
    // reads back as the sentinel.
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the paste");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Paste {
                pasted_text: String::from("hello\nworld"),
                painted_input_pane_moved_by_others_count: 0,
                input_sequence: None,
            },
        },
        "the block crosses whole, line break and all"
    );
}

/// The newest painted frame carries input pane move count `3`: a key the
/// keymap does not bind and a paste, read after that paint, each go up
/// tagged `3`.
#[test]
fn a_typed_key_and_a_paste_go_up_tagged_with_the_painted_move_count() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 3,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let mut control_socket = build_test_control_socket();

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
        },
        Instant::now(),
    );
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("ls"),
        },
        Instant::now(),
    );

    // The sentinel goes out behind both inputs, and the reads stop at it.
    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let mut sent_request_kinds = Vec::new();
    loop {
        let request: IpcRequest = control_socket
            .session_connection
            .recv()
            .expect("read the next request");
        if request.request_id == sentinel_request_id {
            break;
        }
        sent_request_kinds.push(request.request_kind);
    }
    assert_eq!(
        sent_request_kinds,
        vec![
            IpcRequestKind::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'a'
                ))],
                painted_input_pane_moved_by_others_count: 3,
            },
            IpcRequestKind::Paste {
                pasted_text: String::from("ls"),
                painted_input_pane_moved_by_others_count: 3,
                input_sequence: None,
            },
        ]
    );
}

/// A paste and `q` over the open keybinding hint popup each close it and go
/// to no pane. The `a` typed after the popup closed goes up.
#[test]
fn a_paste_a_text_only_key_and_an_unbound_key_over_the_keybinding_hint_popup_only_close_it() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();

    client.open_keybinding_hint_popup(false);
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("ls"),
        },
        Instant::now(),
    );
    assert_eq!(
        client.get_keybinding_hint_popup_content(),
        None,
        "the paste closes it"
    );
    client.open_keybinding_hint_popup(false);
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: build_text_only_key_input(KeyEventKind::Release),
        },
        Instant::now(),
    );
    assert!(
        client.get_keybinding_hint_popup_content().is_some(),
        "a release keeps it open"
    );
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: build_text_only_key_input(KeyEventKind::Press),
        },
        Instant::now(),
    );
    assert_eq!(
        client.get_keybinding_hint_popup_content(),
        None,
        "a key that only carries text closes it"
    );
    client.open_keybinding_hint_popup(false);
    for typed_character in ['q', 'a'] {
        process_runtime_input(
            &mut client,
            &mut control_socket.uplink,
            RuntimeEvent::KeyInput {
                client_id,
                key_input: crate::tests::build_key_input_for_chord(build_plain_chord(
                    typed_character,
                )),
            },
            Instant::now(),
        );
    }

    let sentinel_request_id = control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let mut sent_input_request_kinds = Vec::new();
    loop {
        let request: IpcRequest = control_socket
            .session_connection
            .recv()
            .expect("read the next request");
        if request.request_id == sentinel_request_id {
            break;
        }
        if matches!(
            request.request_kind,
            IpcRequestKind::Keyboard { .. } | IpcRequestKind::Paste { .. }
        ) {
            sent_input_request_kinds.push(request.request_kind);
        }
    }
    assert_eq!(
        sent_input_request_kinds,
        vec![IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 0,
        }]
    );
}

/// A key of `key_event_kind` that carries the text `é` and no key a binding
/// can name.
fn build_text_only_key_input(key_event_kind: KeyEventKind) -> KeyInput {
    KeyInput {
        key: KeyIdentity::Codepoint(TEXT_ONLY_KEY_CODEPOINT),
        key_event_kind,
        shifted_key: None,
        base_layout_key: None,
        associated_text: "é".to_string(),
        modifier_flags: KeyModifierFlags::NONE,
        input_sequence: None,
    }
}

/// The input thread reads `a` while the screen shows a frame with move count
/// `0`. The loop then paints a frame with move count `3` before it takes the
/// read: `a` goes up tagged `0`.
#[test]
fn a_key_read_before_a_paint_and_taken_after_it_keeps_the_move_count_it_was_read_against() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let painted_count_at_read = client
        .get_input_read_clock()
        .get_painted_input_pane_moved_by_others_count();
    let read_stamp = client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), painted_count_at_read);
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 3,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let mut control_socket = build_test_control_socket();
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut control_socket.uplink,
            &mut cell_size_query,
            None,
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::KeyInput {
                    client_id,
                    key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
                }],
                read_stamp,
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );

    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the key");
    assert_eq!(
        request.request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 0,
        }
    );
}

#[test]
fn a_paste_too_big_for_one_frame_sends_nothing_and_warns() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: "a".repeat(MAX_FRAME_BYTE_COUNT as usize + 1),
        },
        Instant::now(),
    );
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);

    // The read runs on its own thread, and a read that gets no frame within the
    // wait fails the test.
    let (read_result_sender, read_result_receiver) = mpsc::channel();
    let mut session_connection = control_socket.session_connection;
    thread::spawn(move || {
        let _ = read_result_sender.send(session_connection.recv::<IpcRequest>());
    });
    let request = read_result_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the uplink still writes after the refused paste")
        .expect("read the request after the paste");

    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Discovery,
        }
    );
    let posted_texts: Vec<String> = client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect();
    assert_eq!(
        posted_texts,
        vec![String::from(
            "The paste is larger than 16 MiB. Nothing was pasted. Paste it in smaller parts."
        )]
    );
}

#[test]
fn a_paste_ends_this_viewers_selection_gesture() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    let mut pending_mouse_actions = Vec::new();

    // Press and drag: the gesture is under way, and the move names a highlight.
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_press(get_content_cell(&mouse_frame, 0)),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point { column: 9, row: 8 }),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(
        pending_mouse_actions
            .last()
            .expect("the drag decided something"),
        &MouseAction::Command(Box::new(Command::Visual(VisualCommand::SetSelection(
            SetSelectionArgs {
                pane_id,
                selection: Selection {
                    selection_kind: SelectionKind::Character,
                    anchor: GridPosition {
                        row_index: 1,
                        column_index: 1
                    },
                    cursor: GridPosition {
                        row_index: 6,
                        column_index: 8
                    },
                },
            }
        ))))
    );

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("hello"),
        },
        Instant::now(),
    );

    // The same move again, with no gesture left to extend.
    pending_mouse_actions.clear();
    handle_mouse_event(
        &mut client,
        &mouse_frame,
        build_mouse_drag(Point {
            column: 20,
            row: 12,
        }),
        Instant::now(),
        &mut pending_mouse_actions,
    );
    assert_eq!(pending_mouse_actions, Vec::new());
}

#[test]
fn earliest_of_two_present_durations_is_the_smaller_either_order() {
    let shorter_duration = Duration::from_millis(5);
    let longer_duration = Duration::from_millis(50);
    assert_eq!(
        select_earliest_duration(Some(shorter_duration), Some(longer_duration)),
        Some(shorter_duration)
    );
    assert_eq!(
        select_earliest_duration(Some(longer_duration), Some(shorter_duration)),
        Some(shorter_duration)
    );
}

#[test]
fn earliest_of_two_equal_durations_returns_that_duration() {
    let equal_duration = Duration::from_millis(10);
    assert_eq!(
        select_earliest_duration(Some(equal_duration), Some(equal_duration)),
        Some(equal_duration)
    );
}

#[test]
fn earliest_falls_back_to_whichever_single_side_is_present() {
    let present_duration = Duration::from_millis(7);
    assert_eq!(
        select_earliest_duration(Some(present_duration), None),
        Some(present_duration)
    );
    assert_eq!(
        select_earliest_duration(None, Some(present_duration)),
        Some(present_duration)
    );
}

#[test]
fn earliest_of_two_absent_durations_is_none() {
    assert_eq!(select_earliest_duration(None, None), None);
}

/// A backend that can reject the buffer draw and the screen clear while
/// keeping the test terminal at a fixed size. It counts every draw and keeps
/// every cell an accepted draw wrote. An accepted clear of the whole screen
/// blanks the kept cells.
struct FailingBackend {
    terminal_size: RatatuiSize,
    should_fail_draw: bool,
    draw_count: Arc<AtomicUsize>,
    drawn_buffer: Arc<Mutex<Buffer>>,
}

impl FailingBackend {
    fn from_terminal_size(terminal_size: Size) -> Self {
        Self::from_terminal_size_with_draw_count(terminal_size, Arc::new(AtomicUsize::new(0)))
    }

    fn from_terminal_size_with_draw_count(
        terminal_size: Size,
        draw_count: Arc<AtomicUsize>,
    ) -> Self {
        FailingBackend {
            terminal_size: RatatuiSize {
                width: terminal_size.column_count,
                height: terminal_size.row_count,
            },
            should_fail_draw: false,
            draw_count,
            drawn_buffer: Arc::new(Mutex::new(Buffer::empty(ratatui::layout::Rect::new(
                0,
                0,
                terminal_size.column_count,
                terminal_size.row_count,
            )))),
        }
    }

    /// Return the cells every accepted draw wrote, shared with this backend.
    fn share_drawn_buffer(&self) -> Arc<Mutex<Buffer>> {
        Arc::clone(&self.drawn_buffer)
    }
}

impl Backend for FailingBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, cell_updates: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.draw_count.fetch_add(1, Ordering::Relaxed);
        if self.should_fail_draw {
            return Err(io::Error::other("the test backend rejected the draw"));
        }
        let mut drawn_buffer = self.drawn_buffer.lock().expect("the drawn buffer lock");
        for (column_index, row_index, drawn_cell) in cell_updates {
            drawn_buffer[(column_index, row_index)] = drawn_cell.clone();
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        Ok(Position::ORIGIN)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, _position: P) -> Result<(), Self::Error> {
        Ok(())
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        if self.should_fail_draw {
            return Err(io::Error::other("the test backend rejected the clear"));
        }
        if clear_type == ClearType::All {
            self.drawn_buffer
                .lock()
                .expect("the drawn buffer lock")
                .reset();
        }
        Ok(())
    }

    fn size(&self) -> Result<RatatuiSize, Self::Error> {
        Ok(self.terminal_size)
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        Ok(WindowSize {
            columns_rows: self.terminal_size,
            pixels: RatatuiSize {
                width: 0,
                height: 0,
            },
        })
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Wait up to five seconds for `drawn_buffer` to equal `expected_buffer` once
/// `draw_count` has reached `minimum_draw_count`, and return whether it did.
fn wait_for_drawn_buffer(
    draw_count: &AtomicUsize,
    minimum_draw_count: usize,
    drawn_buffer: &Mutex<Buffer>,
    expected_buffer: &Buffer,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    let is_expected_buffer_drawn = || {
        draw_count.load(Ordering::Relaxed) >= minimum_draw_count
            && *drawn_buffer.lock().expect("the drawn buffer lock") == *expected_buffer
    };
    while !is_expected_buffer_drawn() && Instant::now() < deadline {
        std::thread::sleep(crate::tests::TEST_POLL_INTERVAL_DURATION);
    }
    is_expected_buffer_drawn()
}

/// Return the cells a fresh viewer draws for `render_snapshot` on a screen of
/// [`TEST_VIEWPORT_SIZE`].
fn build_reference_drawn_buffer(render_snapshot: &RenderSnapshot) -> Buffer {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    screen.pending_snapshot = Some(render_snapshot.clone());
    screen
        .commit_pending_snapshot(&mut client, Instant::now())
        .expect("the reference frame paints");
    screen.paint_driver.backend.buffer().clone()
}

/// Wait up to five seconds for `draw_count` to reach `expected_draw_count`,
/// and return whether it did.
fn wait_for_draw_count(draw_count: &AtomicUsize, expected_draw_count: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while draw_count.load(Ordering::Relaxed) < expected_draw_count && Instant::now() < deadline {
        std::thread::sleep(crate::tests::TEST_POLL_INTERVAL_DURATION);
    }
    draw_count.load(Ordering::Relaxed) >= expected_draw_count
}

/// A screen drawing into memory at [`TEST_VIEWPORT_SIZE`], 80 by 24 cells.
pub(super) fn build_test_screen() -> Screen<TestBackend> {
    Screen::from_backend_and_viewport_size(
        TestBackend::new(
            TEST_VIEWPORT_SIZE.column_count,
            TEST_VIEWPORT_SIZE.row_count,
        ),
        TEST_VIEWPORT_SIZE,
    )
}

fn build_native_image_snapshot() -> RenderSnapshot {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let image_record = Arc::new(ImageRecord {
        protocol: GraphicsProtocol::Kitty,
        image: Arc::new(DecodedImage {
            pixel_width: 1,
            pixel_height: 1,
            rgba_bytes: vec![255, 0, 0, 255],
        }),
        animation: None,
        action: ImageAction::TransmitAndDisplay,
        display: ImageDisplay::default(),
        anchor: (0, 0),
    });
    let image_placement_snapshot =
        ImagePlacementSnapshot::from_image_record(1, image_record, (0, 0), 1, 1)
            .expect("the test image placement is valid");

    RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: SessionId::new(),
            session_name: String::from("session"),
            active_tab_snapshot: TabSnapshot {
                tab_id,
                tab_name: String::from("tab"),
                layout_area: LayoutAreaSnapshot {
                    solved_size: TEST_VIEWPORT_SIZE,
                    pane_slots: vec![PaneSlot {
                        pane_id,
                        outer_rect: Rect::from_origin_and_size(
                            Point { column: 0, row: 0 },
                            TEST_VIEWPORT_SIZE,
                        ),
                        content_rect: Some(Rect::from_origin_and_size(
                            Point { column: 0, row: 1 },
                            Size {
                                column_count: TEST_VIEWPORT_SIZE.column_count,
                                row_count: TEST_VIEWPORT_SIZE.row_count - 2,
                            },
                        )),
                        is_visible: true,
                        is_suppressed: false,
                    }],
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
                last_pane_placement: None,
            },
            tabs_metadata: vec![TabMetadata {
                tab_id,
                tab_name: String::from("tab"),
                tab_index: 0,
                is_active: true,
                has_waiting_pane: false,
                pane_name: None,
                pane_folder: None,
            }],
            floating_pane_slots: Vec::new(),
            floating_panes: Vec::new(),
            peers: Vec::new(),
            waiting_pane_count: 0,
        },
        pane_snapshots: vec![PaneSnapshot {
            pane_id,
            hyperlink_pane_number: None,
            hyperlinks: Vec::new(),
            pane_name: None,
            pane_folder: None,
            cursor_snapshot: CursorSnapshot {
                row_index: 0,
                column_index: 0,
                is_visible: false,
                is_blinking: false,
                shape: None,
            },
            terminal_grid_view: Some(GridView::from_grid(
                &Grid::build_blank(
                    TEST_VIEWPORT_SIZE.row_count - 2,
                    TEST_VIEWPORT_SIZE.column_count,
                    Style::default(),
                ),
                0,
            )),
            image_placement_snapshots: vec![image_placement_snapshot],
            is_reverse_video: false,
            mouse_tracking: MouseTracking::Off,
            is_alternate_scroll_enabled: false,
            is_on_alternate_screen: false,
            view_top_row_index: 0,
            selection_spans: None,
            has_selection: false,
            scrollback_metadata: ScrollbackMetadata {
                retained_line_count: 0,
            },
            is_waiting: false,
            input_sequences: None,
        }],
        client_snapshot: ClientSnapshot {
            client_id: ClientId::new(),
            color_index: 0,
            label: String::new(),
            viewport_size: TEST_VIEWPORT_SIZE,
            active_tab_id: tab_id,
            focused_pane_id: Some(pane_id),
            active_tab_focused_pane_id: Some(pane_id),
            lock_mode: LockMode::Normal,
            last_settled_lock_command_id: None,
            last_applied_floating_pane_move_command_id: None,
            last_applied_placement_command_id: None,
            is_mouse_selection_enabled: false,
            typed_pane_id: None,
            input_pane_moved_by_others_count: 0,
            dropped_input_request_count: 0,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        },
        placement_preview: None,
    }
}

/// A screen whose backend can fail its next buffer draw.
fn build_failing_screen() -> Screen<FailingBackend> {
    Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size(TEST_VIEWPORT_SIZE),
        TEST_VIEWPORT_SIZE,
    )
}

#[test]
fn a_screen_starts_with_the_compiled_in_region_solve() {
    let screen = build_test_screen();

    assert_eq!(screen.committed_regions.viewport_size, TEST_VIEWPORT_SIZE);
    assert_eq!(screen.committed_regions.region_input_revision, 0);
    assert_eq!(
        screen.committed_regions.solved_regions.pane_rect,
        Rect::from_origin_and_size(
            Point { column: 0, row: 1 },
            Size {
                column_count: TEST_VIEWPORT_SIZE.column_count,
                row_count: TEST_VIEWPORT_SIZE.row_count - 2,
            },
        )
    );
}

#[test]
fn a_new_viewport_commits_a_new_region_revision_with_the_painted_frame() {
    let mut screen =
        Screen::from_backend_and_viewport_size(TestBackend::new(100, 30), TEST_VIEWPORT_SIZE);
    let mut client = build_test_client();
    client.set_viewport_size(Size {
        column_count: 100,
        row_count: 30,
    });

    let mouse_frame = screen
        .draw_painted_frame(
            &mut client,
            Box::new(build_test_painted_frame_with_viewport_size(Size {
                column_count: 100,
                row_count: 30,
            })),
        )
        .expect("paint");

    assert_eq!(
        screen.committed_regions.viewport_size,
        Size {
            column_count: 100,
            row_count: 30
        }
    );
    assert_eq!(screen.committed_regions.region_input_revision, 1);
    assert_eq!(mouse_frame.committed_regions, screen.committed_regions);
}

#[test]
fn an_in_flight_frame_uses_its_own_viewport_for_region_geometry() {
    let mut screen =
        Screen::from_backend_and_viewport_size(TestBackend::new(120, 40), TEST_VIEWPORT_SIZE);
    let mut client = build_test_client();
    let resized_viewport_size = Size {
        column_count: 120,
        row_count: 40,
    };
    client.set_viewport_size(resized_viewport_size);

    let mouse_frame = screen
        .draw_painted_frame(&mut client, Box::new(build_test_painted_frame()))
        .expect("paint");
    let expected_committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);

    assert_eq!(mouse_frame.committed_regions, expected_committed_regions);
    assert_eq!(screen.committed_regions, expected_committed_regions);
}

#[test]
fn a_failed_paint_keeps_the_visible_frame_and_viewer_state_paired() {
    let mut screen = build_failing_screen();
    let mut client = build_test_client();

    screen
        .draw_painted_frame(
            &mut client,
            Box::new(build_test_painted_frame_with_lock_mode(LockMode::Normal)),
        )
        .expect("the first frame paints");
    let shown_viewer_paint_before = screen.shown_viewer_paint.clone();
    let snapshot_before = screen.last_snapshot.clone();
    let committed_regions_before = screen.committed_regions.clone();

    let sequence_opener_chord = get_sequence_opener(&client);
    assert_eq!(
        client.resolve_key(
            sequence_opener_chord,
            build_input_read_stamp(Instant::now())
        ),
        KeyOutcome::Pending
    );

    let mut failed_frame = build_test_painted_frame_with_lock_mode(LockMode::Locked);
    failed_frame.session_snapshot.session_name = String::from("next");
    failed_frame.client_snapshot.is_mouse_selection_enabled = true;
    screen.paint_driver.backend.should_fail_draw = true;

    assert_eq!(
        screen.draw_painted_frame(&mut client, Box::new(failed_frame)),
        None,
        "the backend rejects the frame"
    );
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert!(!client.is_mouse_selection_enabled());
    assert_eq!(
        client.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(sequence_opener_chord))
    );
    assert_eq!(screen.shown_viewer_paint, shown_viewer_paint_before);
    assert_eq!(screen.last_snapshot, snapshot_before);
    assert_eq!(screen.committed_regions, committed_regions_before);
    assert_eq!(screen.last_window_title, "session");

    screen.paint_driver.backend.should_fail_draw = false;
    let mut next_frame = build_test_painted_frame_with_lock_mode(LockMode::Locked);
    next_frame.session_snapshot.session_name = String::from("next");
    next_frame.client_snapshot.is_mouse_selection_enabled = true;

    screen
        .draw_painted_frame(&mut client, Box::new(next_frame))
        .expect("the next paint succeeds");
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    assert!(client.is_mouse_selection_enabled());
    assert_eq!(client.get_pending_key_sequence(), None);
    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .map(|viewer_paint| viewer_paint.lock_mode),
        Some(LockMode::Locked)
    );
    assert_eq!(screen.last_window_title, "next");
}

/// Draw a Normal-mode frame focused on a new pane, open pane placement mode
/// for that pane until Esc, and draw the placement view. Returns the drawn
/// frame and the source pane.
fn draw_pane_placement_mode<B: Backend>(
    client: &mut Client,
    screen: &mut Screen<B>,
) -> (PaintedFrame, PaneId) {
    let source_pane_id = PaneId::new();
    let mut painted_frame = build_test_painted_frame_with_lock_mode(LockMode::Normal);
    painted_frame.client_snapshot.focused_pane_id = Some(source_pane_id);
    painted_frame.client_snapshot.active_tab_focused_pane_id = Some(source_pane_id);
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(client, Box::new(painted_frame.clone()))
        .expect("the first frame paints");
    assert!(client.begin_placement_mode());
    assert_eq!(
        client.find_placement_preview_target(),
        Some(PanePlacementPreviewTarget {
            source_pane_id,
            destination_tab_id: active_tab_id,
        })
    );
    screen
        .refresh(client, Some(active_tab_id))
        .expect("the placement view draws");
    (painted_frame, source_pane_id)
}

/// A preview of `source_pane_id` within tab `tab_id`, which holds
/// `[source_pane_id | target_pane_id]` solved over the test viewport
/// ([`crate::tests::build_solved_placement_snapshot`]).
fn build_side_by_side_placement_snapshot(
    source_pane_id: PaneId,
    target_pane_id: PaneId,
    tab_id: TabId,
) -> PlacementSnapshot {
    crate::tests::build_solved_placement_snapshot(
        source_pane_id,
        tab_id,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(source_pane_id),
                LayoutNode::Pane(target_pane_id),
            ],
        )),
    )
}

/// Set the target of the open pane placement mode to a swap with a new pane,
/// and return that target.
fn set_placement_swap_target(client: &mut Client) -> TiledPlacementTarget {
    let placement_target = TiledPlacementTarget::Swap {
        target_pane_id: PaneId::new(),
    };
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .placement_target = Some(placement_target.clone());
    placement_target
}

#[test]
fn a_frame_that_ends_pane_placement_mode_draws_once_without_it() {
    type FrameChange = fn(&mut PaintedFrame);
    let frame_changes: [(&str, FrameChange); 4] = [
        ("a new lock mode", |painted_frame| {
            painted_frame.client_snapshot.lock_mode = LockMode::Locked;
        }),
        ("mouse select turning on", |painted_frame| {
            painted_frame.client_snapshot.is_mouse_selection_enabled = true;
        }),
        ("a new active tab", |painted_frame| {
            let next_tab_id = TabId::new();
            painted_frame.client_snapshot.active_tab_id = next_tab_id;
            painted_frame.session_snapshot.active_tab_snapshot.tab_id = next_tab_id;
        }),
        ("focus on another pane", |painted_frame| {
            painted_frame.client_snapshot.focused_pane_id = Some(PaneId::new());
        }),
    ];
    for (frame_change_name, apply_frame_change) in frame_changes {
        let mut client = build_test_client();
        let mut screen = build_test_screen();
        let (mut next_frame, _) = draw_pane_placement_mode(&mut client, &mut screen);
        apply_frame_change(&mut next_frame);
        let next_active_tab_id = next_frame.client_snapshot.active_tab_id;
        let next_lock_mode = next_frame.client_snapshot.lock_mode;

        screen
            .draw_painted_frame(&mut client, Box::new(next_frame))
            .expect("the next frame paints");

        assert_eq!(
            client.placement_state.placement_mode, None,
            "{frame_change_name}"
        );
        let shown_viewer_paint = screen
            .shown_viewer_paint
            .clone()
            .expect("the next frame is shown");
        assert_eq!(
            shown_viewer_paint.lock_mode, next_lock_mode,
            "{frame_change_name}"
        );
        assert!(
            !shown_viewer_paint.chrome.is_pane_placement_visible,
            "{frame_change_name}"
        );
        assert_eq!(
            shown_viewer_paint.placement_presentation, None,
            "{frame_change_name}"
        );
        assert!(
            screen
                .refresh(&mut client, Some(next_active_tab_id))
                .is_none(),
            "{frame_change_name} draws once"
        );
    }
}

#[test]
fn a_frame_whose_new_preview_refuses_the_unconfirmed_target_draws_once_without_it() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let (next_frame, source_pane_id) = draw_pane_placement_mode(&mut client, &mut screen);
    let active_tab_id = next_frame.client_snapshot.active_tab_id;
    set_placement_swap_target(&mut client);
    screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the target draws");
    // The source pane fills the tab alone, so the swap target is in no slot.
    let placement_preview =
        PlacementPreview::Available(Box::new(crate::tests::build_solved_placement_snapshot(
            source_pane_id,
            active_tab_id,
            LayoutNode::Pane(source_pane_id),
        )));

    screen
        .draw_painted_frame_with_placement_preview(
            &mut client,
            Box::new(next_frame),
            Some(Arc::new(placement_preview)),
        )
        .expect("the next frame paints");

    assert_eq!(client.get_placement_target(), None);
    let shown_viewer_paint = screen
        .shown_viewer_paint
        .clone()
        .expect("the next frame is shown");
    assert_eq!(shown_viewer_paint.placement_target, None);
    assert!(shown_viewer_paint.chrome.is_pane_placement_visible);
    assert!(screen.refresh(&mut client, Some(active_tab_id)).is_none());
}

#[test]
fn a_frame_showing_this_viewers_committed_placement_draws_once_with_loading_preview() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let (mut next_frame, source_pane_id) = draw_pane_placement_mode(&mut client, &mut screen);
    let active_tab_id = next_frame.client_snapshot.active_tab_id;
    set_placement_swap_target(&mut client);
    let command_id = CommandId::new();
    crate::tests::record_pending_placement_command(&mut client, command_id);
    next_frame.client_snapshot.last_applied_placement_command_id = Some(command_id);

    screen
        .draw_painted_frame(&mut client, Box::new(next_frame))
        .expect("the committed frame paints");

    assert!(!client.is_placement_confirmation_pending());
    let shown_viewer_paint = screen
        .shown_viewer_paint
        .clone()
        .expect("the committed frame is shown");
    assert_eq!(shown_viewer_paint.placement_target, None);
    assert_eq!(
        shown_viewer_paint
            .placement_presentation
            .map(|placement_presentation| (
                placement_presentation.source_pane_id,
                placement_presentation.source_message.full_text
            )),
        Some((source_pane_id, "Moving pane: loading this tab".to_string()))
    );
    assert!(screen.refresh(&mut client, Some(active_tab_id)).is_none());
}

#[test]
fn a_failed_paint_keeps_the_placement_confirmation_waiting_for_its_frame() {
    let mut client = build_test_client();
    let mut screen = build_failing_screen();
    let (mut next_frame, _) = draw_pane_placement_mode(&mut client, &mut screen);
    let placement_target = set_placement_swap_target(&mut client);
    let command_id = CommandId::new();
    crate::tests::record_pending_placement_command(&mut client, command_id);
    next_frame.client_snapshot.last_applied_placement_command_id = Some(command_id);
    next_frame.session_snapshot.session_name = "renamed".to_string();
    screen.paint_driver.backend.should_fail_draw = true;

    assert_eq!(
        screen.draw_painted_frame(&mut client, Box::new(next_frame.clone())),
        None,
        "the backend rejects the frame"
    );
    assert_eq!(client.get_pending_placement_command_id(), Some(command_id));
    assert_eq!(
        client.get_placement_target().cloned(),
        Some(placement_target)
    );

    screen.paint_driver.backend.should_fail_draw = false;
    screen
        .draw_painted_frame(&mut client, Box::new(next_frame))
        .expect("the frame paints on the next attempt");
    assert_eq!(client.get_pending_placement_command_id(), None);
    assert_eq!(client.get_placement_target(), None);
}

#[test]
fn an_image_output_failure_keeps_the_committed_text_frame() {
    let io_error = io::Error::new(io::ErrorKind::BrokenPipe, "image output closed");
    let paint_result: Result<(), terminal::PaintError<io::Error>> =
        Err(terminal::PaintError::Image(io_error));

    assert!(!is_frame_committed(paint_result));
}

#[test]
fn a_failed_native_frame_keeps_an_idle_retry_wakeup() {
    let mut screen = Screen::from_backend_with_graphics_support(
        TestBackend::new(
            TEST_VIEWPORT_SIZE.column_count,
            TEST_VIEWPORT_SIZE.row_count,
        ),
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Kitty,
        None,
    );
    screen.pending_snapshot = Some(build_native_image_snapshot());
    screen.image_output_state.fail_frame_commit();

    assert_eq!(
        screen.compute_next_image_wakeup(),
        Some(FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION),
        "a retained snapshot must wake an idle attachment"
    );
}

#[test]
fn a_screen_that_forgot_its_session_draws_no_frame_of_it_again() {
    let mut screen = Screen::from_backend_with_graphics_support(
        FailingBackend::from_terminal_size(TEST_VIEWPORT_SIZE),
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Unsupported,
        None,
    );
    let mut client = build_test_client();
    let render_snapshot = build_native_image_snapshot();
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    screen
        .draw_snapshot(&mut client, render_snapshot)
        .expect("the frame paints");

    screen.forget_session();

    assert!(screen.shown_tab_snapshot.is_none());
    assert!(screen
        .refresh(&mut build_test_client(), Some(active_tab_id))
        .is_none());
}

#[test]
fn a_repeated_native_frame_failure_uses_capped_retry_delay() {
    let mut screen = Screen::from_backend_with_graphics_support(
        FailingBackend::from_terminal_size(TEST_VIEWPORT_SIZE),
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Kitty,
        None,
    );
    let mut client = build_test_client();
    let native_image_snapshot = build_native_image_snapshot();
    let active_tab_id = native_image_snapshot.client_snapshot.active_tab_id;
    screen.paint_driver.backend.should_fail_draw = true;

    assert_eq!(
        screen.draw_snapshot(&mut client, native_image_snapshot.clone()),
        None
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(screen.pending_snapshot, Some(native_image_snapshot));
    assert_eq!(screen.native_retry_delay, Duration::from_millis(2));

    let mut expected_delay = Duration::from_millis(2);
    while expected_delay < MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION {
        let retry_at = screen
            .native_retry_at
            .expect("a failed commit has a deadline");
        assert_eq!(
            screen.compute_next_image_wakeup_at(retry_at - expected_delay),
            Some(expected_delay)
        );
        let refresh_outcome = screen.refresh_at(
            &mut client,
            Some(active_tab_id),
            retry_at - Duration::from_nanos(1),
        );
        assert_eq!(
            refresh_outcome, None,
            "input events before the retry deadline must not retry the frame"
        );
        assert_eq!(screen.native_retry_delay, expected_delay);
        loop {
            let retry_at = screen.native_retry_at.expect("the retry remains scheduled");
            screen.refresh_at(&mut client, Some(active_tab_id), retry_at);
            assert!(
                Instant::now() < deadline,
                "native image retry did not reach the next failed commit."
            );
            if screen.native_retry_delay > expected_delay {
                break;
            }
            std::thread::sleep(crate::tests::TEST_POLL_INTERVAL_DURATION);
        }
        expected_delay = expected_delay
            .saturating_mul(2)
            .min(MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION);
    }

    let retry_at = screen
        .native_retry_at
        .expect("the capped retry has a deadline");
    assert_eq!(
        screen.compute_next_image_wakeup_at(retry_at - MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION),
        Some(MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION)
    );
    assert_eq!(
        screen.refresh_at(&mut client, Some(active_tab_id), retry_at),
        None
    );
    assert_eq!(
        screen.native_retry_delay,
        MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION
    );

    screen.paint_driver.backend.should_fail_draw = false;
    while screen.pending_snapshot.is_some() {
        let retry_at = screen.native_retry_at.expect("the retry remains scheduled");
        screen.refresh_at(&mut client, Some(active_tab_id), retry_at);
        assert!(
            Instant::now() < deadline,
            "native image output did not recover after the writer recovered"
        );
        std::thread::sleep(crate::tests::TEST_POLL_INTERVAL_DURATION);
    }
    assert_eq!(
        screen.native_retry_delay,
        FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION
    );
}

#[test]
fn a_native_retry_delay_resets_when_output_connection_resets() {
    let mut screen = Screen::from_backend_with_graphics_support(
        TestBackend::new(
            TEST_VIEWPORT_SIZE.column_count,
            TEST_VIEWPORT_SIZE.row_count,
        ),
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Kitty,
        None,
    );
    screen.native_retry_delay = MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION;
    screen.native_retry_at = Some(Instant::now());

    screen.reset_connection();

    assert_eq!(
        screen.native_retry_delay,
        FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION
    );
    assert_eq!(screen.native_retry_at, None);
}

#[test]
fn a_pending_text_frame_does_not_schedule_an_image_wakeup() {
    let mut screen = build_test_screen();
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame(),
    )));

    assert_eq!(screen.compute_next_image_wakeup(), None);
}

#[test]
fn a_native_image_frame_paints_its_text_at_once_and_its_image_after_the_worker_wakes_the_loop() {
    let (image_output_ready_sender, image_output_ready_receiver) = mpsc::channel();
    let mut screen = Screen::with_graphics_support(
        terminal::PaintDriver::from_backend(
            TestBackend::new(
                TEST_VIEWPORT_SIZE.column_count,
                TEST_VIEWPORT_SIZE.row_count,
            ),
            TEST_VIEWPORT_SIZE,
        ),
        terminal::TerminalOutput::from_terminal_sink(Box::new(io::sink())),
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Kitty,
        None,
        Arc::new(move || {
            let _ = image_output_ready_sender.send(());
        }),
    );
    let mut client = build_test_client();
    let native_image_snapshot = build_native_image_snapshot();
    let active_tab_id = native_image_snapshot.client_snapshot.active_tab_id;
    let image_placement_key = (
        native_image_snapshot.pane_snapshots[0].pane_id,
        native_image_snapshot.pane_snapshots[0].image_placement_snapshots[0].get_placement_id(),
    );

    let expected_session_snapshot = native_image_snapshot.session_snapshot.clone();
    assert_eq!(
        screen
            .draw_snapshot(&mut client, native_image_snapshot)
            .map(|mouse_frame| mouse_frame.session_snapshot),
        Some(expected_session_snapshot.clone()),
        "the text of the frame waited for its image"
    );
    assert_eq!(screen.pending_snapshot, None);
    assert_eq!(screen.image_output_state.list_shown_placement_keys(), []);
    assert_eq!(screen.compute_next_image_wakeup(), None);

    image_output_ready_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the worker ends the upload");
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.session_snapshot),
        Some(expected_session_snapshot)
    );
    assert_eq!(
        screen.image_output_state.list_shown_placement_keys(),
        [image_placement_key]
    );
    assert_eq!(screen.refresh(&mut client, Some(active_tab_id)), None);
    assert_eq!(screen.compute_next_image_wakeup(), None);
}

#[test]
fn native_images_return_after_scrolling_away_for_each_output_protocol() {
    let cell_size = PixelCellSize::from_pixel_dimensions(1, 1).expect("test cell size");
    let output_protocols = [
        terminal::GraphicsSupport::Kitty,
        terminal::GraphicsSupport::Iterm,
        terminal::GraphicsSupport::Sixel {
            palette_color_count: 256,
            maximum_pixel_width: None,
            maximum_pixel_height: None,
        },
    ];

    for graphics_support in output_protocols {
        let mut screen = Screen::from_backend_with_graphics_support(
            TestBackend::new(
                TEST_VIEWPORT_SIZE.column_count,
                TEST_VIEWPORT_SIZE.row_count,
            ),
            TEST_VIEWPORT_SIZE,
            graphics_support,
            Some(cell_size),
        );
        let mut client = build_test_client();
        let image_render_snapshot = build_native_image_snapshot();
        let active_tab_id = image_render_snapshot.client_snapshot.active_tab_id;
        let image_placement_key = (
            image_render_snapshot.pane_snapshots[0].pane_id,
            image_render_snapshot.pane_snapshots[0].image_placement_snapshots[0].get_placement_id(),
        );
        let mut scrolled_away_render_snapshot = image_render_snapshot.clone();
        for pane_snapshot in &mut scrolled_away_render_snapshot.pane_snapshots {
            pane_snapshot.image_placement_snapshots.clear();
        }
        let expected_session_snapshot = image_render_snapshot.session_snapshot.clone();

        assert_eq!(
            screen
                .draw_snapshot(&mut client, image_render_snapshot.clone())
                .map(|mouse_frame| mouse_frame.session_snapshot),
            Some(expected_session_snapshot.clone()),
            "{graphics_support:?} text waited for the image"
        );
        wait_for_native_image_output(&mut screen, &mut client, active_tab_id);
        assert_eq!(
            screen.image_output_state.list_shown_placement_keys(),
            [image_placement_key],
            "{graphics_support:?}"
        );

        assert_eq!(
            screen
                .draw_snapshot(&mut client, scrolled_away_render_snapshot)
                .map(|mouse_frame| mouse_frame.session_snapshot),
            Some(expected_session_snapshot.clone()),
            "{graphics_support:?} must commit the frame with no visible image"
        );
        assert_eq!(
            screen.image_output_state.list_shown_placement_keys(),
            [],
            "{graphics_support:?}"
        );

        assert_eq!(
            screen
                .draw_snapshot(&mut client, image_render_snapshot)
                .map(|mouse_frame| mouse_frame.session_snapshot),
            Some(expected_session_snapshot.clone()),
            "{graphics_support:?} text waited for the returning image"
        );
        wait_for_native_image_output(&mut screen, &mut client, active_tab_id);
        assert_eq!(
            screen.image_output_state.list_shown_placement_keys(),
            [image_placement_key],
            "{graphics_support:?}"
        );
    }
}

/// Refresh `screen` until its image output has no request running or
/// waiting, and no result left to show.
fn wait_for_native_image_output(
    screen: &mut Screen<TestBackend>,
    client: &mut Client,
    active_tab_id: TabId,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while screen.image_output_state.is_work_pending() {
        screen.refresh(client, Some(active_tab_id));
        assert!(
            Instant::now() < deadline,
            "native image output did not settle"
        );
        std::thread::sleep(crate::tests::TEST_POLL_INTERVAL_DURATION);
    }
    assert_eq!(screen.pending_snapshot, None);
    assert_eq!(screen.compute_next_image_wakeup(), None);
}

#[test]
fn confirming_keyboard_placement_repaints_without_resize() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint the committed frame");

    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    crate::tests::hold_placement_snapshot(
        &mut client,
        build_side_by_side_placement_snapshot(source_pane_id, target_pane_id, active_tab_id),
    );
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: Some(TiledPlacementTarget::Swap { target_pane_id }),
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
    screen.refresh(&mut client, Some(active_tab_id));
    let paint_before_confirmation = screen
        .shown_viewer_paint
        .clone()
        .expect("the placement draft is painted");

    assert_eq!(
        client.submit_placement_command(),
        Some(crate::tests::build_expected_confirm_placement(
            &client,
            source_pane_id,
            TiledPlacementTarget::Swap { target_pane_id },
        ))
    );
    assert!(client.is_placement_confirmation_pending());
    screen.refresh(&mut client, Some(active_tab_id));

    let paint_after_confirmation = screen
        .shown_viewer_paint
        .as_ref()
        .expect("the confirmation repaint is recorded");
    assert_eq!(
        paint_before_confirmation
            .placement_presentation
            .map(|placement_presentation| placement_presentation.source_message),
        Some(PanePlacementMessage {
            full_text: "Moving pane will land here".to_string(),
            compact_text: "Moving pane",
            detail_text: Some("Enter to place · Esc to cancel".to_string()),
        })
    );
    assert_eq!(
        paint_after_confirmation
            .placement_presentation
            .as_ref()
            .map(|placement_presentation| (
                placement_presentation.source_pane_id,
                &placement_presentation.source_message
            )),
        Some((
            source_pane_id,
            &PanePlacementMessage {
                full_text: "Placing this pane…".to_string(),
                compact_text: "Placing…",
                detail_text: Some("Waiting for session".to_string()),
            }
        ))
    );

    let mut authoritative_frame = build_test_painted_frame();
    authoritative_frame
        .session_snapshot
        .active_tab_snapshot
        .tab_id = active_tab_id;
    authoritative_frame.client_snapshot.active_tab_id = active_tab_id;
    authoritative_frame
        .client_snapshot
        .last_applied_placement_command_id = client.get_pending_placement_command_id();
    screen
        .draw_painted_frame(&mut client, Box::new(authoritative_frame))
        .expect("paint the authoritative placement result");
    screen.refresh(&mut client, Some(active_tab_id));

    assert!(!client.is_placement_confirmation_pending());
    assert_eq!(client.get_placement_target(), None);
    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .and_then(|viewer_paint| viewer_paint.placement_target.as_ref()),
        None
    );
}

#[test]
fn mouse_placement_confirmation_clears_confirming_preview_without_resize() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    let session_id = painted_frame.session_snapshot.session_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint the committed frame");

    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    crate::tests::hold_placement_snapshot(
        &mut client,
        build_side_by_side_placement_snapshot(source_pane_id, target_pane_id, active_tab_id),
    );
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: Some(TiledPlacementTarget::Swap { target_pane_id }),
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilDragEnds;
    client
        .client_config
        .should_stay_in_pane_placement_mode_after_placement = false;
    screen.refresh(&mut client, Some(active_tab_id));

    assert_eq!(
        client.submit_placement_command(),
        Some(crate::tests::build_expected_confirm_placement(
            &client,
            source_pane_id,
            TiledPlacementTarget::Swap { target_pane_id },
        ))
    );
    assert!(!client.is_placement_mode_active());
    assert!(client.is_placement_confirmation_pending());
    screen.refresh(&mut client, Some(active_tab_id));

    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .and_then(|viewer_paint| viewer_paint.placement_presentation.as_ref())
            .map(|placement_presentation| placement_presentation.source_message.full_text.as_str()),
        Some("Placing this pane…")
    );
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);

    let mut authoritative_frame = build_test_painted_frame();
    authoritative_frame.session_snapshot.session_id = session_id;
    authoritative_frame
        .session_snapshot
        .active_tab_snapshot
        .tab_id = active_tab_id;
    authoritative_frame.client_snapshot.client_id = client.get_client_id();
    authoritative_frame.client_snapshot.active_tab_id = active_tab_id;
    authoritative_frame
        .client_snapshot
        .last_applied_placement_command_id = client.get_pending_placement_command_id();
    screen
        .draw_painted_frame(&mut client, Box::new(authoritative_frame))
        .expect("paint the accepted mouse placement frame");
    screen.refresh(&mut client, Some(active_tab_id));

    assert!(!client.is_placement_confirmation_pending());
    assert!(!client.is_pane_placement_visible());
    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .and_then(|viewer_paint| viewer_paint.placement_presentation.as_ref()),
        None
    );
}

#[test]
fn enter_submits_keyboard_placement_and_repaints_without_resize() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint the committed frame");

    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    client.set_frame_view(
        active_tab_id,
        Some(source_pane_id),
        Some(source_pane_id),
        vec![active_tab_id],
    );
    crate::tests::hold_placement_snapshot(
        &mut client,
        build_side_by_side_placement_snapshot(source_pane_id, target_pane_id, active_tab_id),
    );
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: Some(TiledPlacementTarget::Swap { target_pane_id }),
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
    screen.refresh(&mut client, Some(active_tab_id));

    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Named(NamedKey::Enter),
            )),
        },
        Instant::now(),
    );
    screen.refresh(&mut client, Some(active_tab_id));

    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let placement_request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the placement command");
    let PlacementInputAction::ConfirmPlacement {
        command_id,
        source_pane_id: confirmed_source_pane_id,
        placement_target,
        expected_placed_tab_layout,
    } = crate::tests::build_expected_confirm_placement(
        &client,
        source_pane_id,
        TiledPlacementTarget::Swap { target_pane_id },
    )
    else {
        panic!("the expected confirmation is a confirmation");
    };
    assert_eq!(
        placement_request.request_kind,
        IpcRequestKind::ConfirmPanePlacement {
            command_id,
            source_pane_id: confirmed_source_pane_id,
            placement_target,
            expected_placed_tab_layout: *expected_placed_tab_layout,
            fired_action: Some(FiredAction {
                action_reference: build_test_action_reference("confirm-pane-placement"),
                painted_input_pane_moved_by_others_count: 0,
            }),
        }
    );
    assert!(client.is_placement_confirmation_pending());
    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .and_then(|viewer_paint| viewer_paint.placement_presentation.as_ref())
            .map(|placement_presentation| placement_presentation.source_message.full_text.as_str()),
        Some("Placing this pane…")
    );
}

#[test]
fn mouse_pickup_previews_and_focuses_the_dragged_pane() {
    let initial_focused_pane_id = PaneId::new();
    let dragged_pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(initial_focused_pane_id),
        build_plain_mouse_pane(dragged_pane_id),
    ]);
    let active_tab_id = mouse_frame.client_snapshot.active_tab_id;
    let screen_pane_content_rect =
        koshi_renderer::find_pane_content_rect(mouse_frame.build_frame_layout(), dragged_pane_id)
            .expect("the dragged pane has visible content");
    let placement_handle_position = Point {
        column: screen_pane_content_rect.origin.column,
        row: screen_pane_content_rect.origin.row - 1,
    };
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    client.set_frame_view(
        active_tab_id,
        Some(initial_focused_pane_id),
        Some(initial_focused_pane_id),
        vec![active_tab_id],
    );
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(placement_handle_position),
        &mouse_frame,
        Instant::now(),
    );
    let mouse_frame = MouseFrame {
        viewer_chrome: client.build_viewer_chrome(
            active_tab_id,
            &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
        ),
        ..mouse_frame
    };
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut pending_mouse_actions = Vec::new();

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: build_mouse_press(placement_handle_position),
                }],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut pending_mouse_actions,
        ),
        ControlFlow::Continue(())
    );
    assert_eq!(client.get_placement_source_pane_id(), Some(dragged_pane_id));
    assert_eq!(
        pending_mouse_actions,
        Vec::new(),
        "pane placement takes the press"
    );

    assert_eq!(
        client.find_placement_preview_target(),
        Some(PanePlacementPreviewTarget {
            source_pane_id: dragged_pane_id,
            destination_tab_id: active_tab_id,
        })
    );

    let focus_request = request_receiver
        .try_recv()
        .expect("read the source focus command");
    assert_eq!(focus_request.request_id, FIRST_POST_ATTACH_REQUEST_ID);
    let IpcRequestKind::SubmitCommand {
        command_envelope: focus_envelope,
        ..
    } = focus_request.request_kind
    else {
        panic!("the mouse pickup focuses its dragged pane");
    };
    assert_eq!(
        focus_envelope.command_source,
        CommandSource::Mouse { client_id }
    );
    assert_eq!(
        focus_envelope.command,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(dragged_pane_id),
            client_id: None,
        })
    );
    let sentinel_request_id = uplink.send_request(IpcRequestKind::Discovery);
    assert_eq!(
        request_receiver
            .try_recv()
            .expect("read the request after pickup"),
        IpcRequest {
            request_id: sentinel_request_id,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn attachment_commits_entered_pane_swap_without_waiting_for_resize() {
    assert_attachment_commits_pane_swap_without_waiting_for_resize(
        PlacementModeLifetime::UntilCancelled,
        true,
    );
}

#[test]
fn attachment_commits_a_handle_drag_swap_and_ends_the_mode_with_either_stay_setting() {
    for should_stay_in_pane_placement_mode_after_placement in [true, false] {
        assert_attachment_commits_pane_swap_without_waiting_for_resize(
            PlacementModeLifetime::UntilDragEnds,
            should_stay_in_pane_placement_mode_after_placement,
        );
    }
}

#[test]
fn attachment_commits_entered_pane_swap_and_ends_pane_placement_mode_when_staying_is_off() {
    assert_attachment_commits_pane_swap_without_waiting_for_resize(
        PlacementModeLifetime::UntilCancelled,
        false,
    );
}

fn assert_attachment_commits_pane_swap_without_waiting_for_resize(
    placement_mode_lifetime: PlacementModeLifetime,
    should_stay_in_pane_placement_mode_after_placement: bool,
) {
    let mut client = build_test_client();
    client
        .client_config
        .should_stay_in_pane_placement_mode_after_placement =
        should_stay_in_pane_placement_mode_after_placement;
    client.client_config.should_reduce_motion = true;
    let client_id = client.get_client_id();
    let session_id = SessionId::new();
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let mut initial_frame = build_test_painted_frame();
    let active_tab_id = initial_frame.client_snapshot.active_tab_id;
    let source_outer_rect = Rect::from_origin_and_size(
        Point { column: 0, row: 0 },
        Size {
            column_count: 39,
            row_count: 22,
        },
    );
    let target_outer_rect = Rect::from_origin_and_size(
        Point { column: 41, row: 0 },
        Size {
            column_count: 39,
            row_count: 22,
        },
    );
    let build_frame_slot = |pane_id, outer_rect| FrameSlot {
        pane_id,
        outer_rect,
        content_rect: Some(outer_rect.compute_inner_with_border()),
        is_visible: true,
        is_suppressed: false,
    };
    initial_frame.session_snapshot.session_id = session_id;
    initial_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots = vec![
        build_frame_slot(source_pane_id, source_outer_rect),
        build_frame_slot(target_pane_id, target_outer_rect),
    ];
    initial_frame.client_snapshot.client_id = client_id;
    initial_frame.client_snapshot.focused_pane_id = Some(source_pane_id);

    let mut committed_frame = initial_frame.clone();
    committed_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .outer_rect = target_outer_rect;
    committed_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .content_rect = Some(target_outer_rect.compute_inner_with_border());
    committed_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[1]
        .outer_rect = source_outer_rect;
    committed_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[1]
        .content_rect = Some(source_outer_rect.compute_inner_with_border());

    // Each frame previews the tab `[first | second]` of `leaf_pane_ids`, with
    // the slots that frame draws in that leaf order.
    let build_frame_placement_snapshot =
        |painted_frame: &PaintedFrame, leaf_pane_ids: [PaneId; 2]| {
            let mut placement_snapshot = crate::tests::build_solved_placement_snapshot(
                source_pane_id,
                active_tab_id,
                LayoutNode::Split(SplitNode::with_equal_weights(
                    SplitDirection::Horizontal,
                    leaf_pane_ids.map(LayoutNode::Pane).to_vec(),
                )),
            );
            let frame_pane_slots =
                build_render_snapshot(&build_received_painted_frame(painted_frame.clone()))
                    .session_snapshot
                    .active_tab_snapshot
                    .layout_area
                    .pane_slots;
            get_source_tab_snapshot_mut(&mut placement_snapshot)
                .tab_snapshot
                .layout_area
                .pane_slots = leaf_pane_ids
                .iter()
                .map(|pane_id| {
                    frame_pane_slots
                        .iter()
                        .find(|pane_slot| pane_slot.pane_id == *pane_id)
                        .cloned()
                        .expect("the frame draws the pane")
                })
                .collect();
            placement_snapshot
        };
    let initial_placement_snapshot =
        build_frame_placement_snapshot(&initial_frame, [source_pane_id, target_pane_id]);
    let committed_placement_snapshot =
        build_frame_placement_snapshot(&committed_frame, [target_pane_id, source_pane_id]);
    let placement_target = TiledPlacementTarget::Swap { target_pane_id };
    let expected_placed_tab_layout = initial_placement_snapshot
        .build_placed_preview(&placement_target)
        .expect("the tab takes the swap")
        .placed_tab_layout;

    client.set_session_id(session_id);
    client.set_frame_view(
        active_tab_id,
        Some(source_pane_id),
        Some(source_pane_id),
        vec![active_tab_id],
    );
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: (placement_mode_lifetime == PlacementModeLifetime::UntilCancelled)
            .then_some(placement_target.clone()),
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = placement_mode_lifetime;
    let source_drag_position = Point {
        column: source_outer_rect.origin.column + 2,
        row: source_outer_rect.origin.row + 2,
    };
    let target_drag_position = Point {
        column: target_outer_rect.origin.column + 2,
        row: target_outer_rect.origin.row + 2,
    };
    if placement_mode_lifetime == PlacementModeLifetime::UntilDragEnds {
        client.begin_placement_drag(source_drag_position, false);
    }
    let placement_confirmation_events = match placement_mode_lifetime {
        PlacementModeLifetime::UntilCancelled => vec![RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Named(NamedKey::Enter),
            )),
        }],
        PlacementModeLifetime::UntilDragEnds => vec![
            RuntimeEvent::MouseInput {
                client_id,
                mouse_input: build_mouse_drag(target_drag_position),
            },
            RuntimeEvent::MouseInput {
                client_id,
                mouse_input: build_mouse_release(target_drag_position),
            },
        ],
    };
    let expected_draw_count = match placement_mode_lifetime {
        PlacementModeLifetime::UntilCancelled => 3,
        PlacementModeLifetime::UntilDragEnds => 4,
    };
    let expected_fired_action = match placement_mode_lifetime {
        PlacementModeLifetime::UntilCancelled => Some(FiredAction {
            action_reference: build_test_action_reference("confirm-pane-placement"),
            painted_input_pane_moved_by_others_count: 0,
        }),
        PlacementModeLifetime::UntilDragEnds => None,
    };

    let draw_count = Arc::new(AtomicUsize::new(0));
    let mut screen = Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size_with_draw_count(
            TEST_VIEWPORT_SIZE,
            Arc::clone(&draw_count),
        ),
        TEST_VIEWPORT_SIZE,
    );
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let producer_sender = incoming_sender.clone();
    let producer_draw_count = Arc::clone(&draw_count);
    let producer_placement_target = placement_target.clone();
    let producer_thread = thread::spawn(move || -> Result<(bool, CommandId), String> {
        let quit_with = |failure_text: String| {
            let _ = producer_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            Err(failure_text)
        };
        producer_sender
            .send(Incoming::Painted {
                connection_index: INITIAL_CONNECTION_INDEX,
                received_painted_frame: Box::new(
                    build_received_painted_frame_with_placement_preview(
                        initial_frame,
                        PlacementPreview::Available(Box::new(initial_placement_snapshot)),
                    ),
                ),
            })
            .map_err(|send_error| send_error.to_string())?;
        if !wait_for_draw_count(&producer_draw_count, 1) {
            return quit_with(String::from("the initial frame was not drawn"));
        }
        let initial_request_kinds = (0..3)
            .map(|_| {
                request_receiver
                    .recv_timeout(Duration::from_secs(5))
                    .map(|ipc_request| ipc_request.request_kind)
            })
            .collect::<Vec<_>>();
        let expected_initial_request_kinds = vec![
            Ok(IpcRequestKind::SetPanePlacementPreview {
                placement_target: Some(PanePlacementPreviewTarget {
                    source_pane_id,
                    destination_tab_id: active_tab_id,
                }),
            }),
            Ok(IpcRequestKind::SetViewerLocalInputMode {
                is_viewer_local_input_mode_on: true,
            }),
            Ok(IpcRequestKind::PaintedUpdate { update_sequence: 1 }),
        ];
        if initial_request_kinds != expected_initial_request_kinds {
            return quit_with(format!(
                "the pass that drew the initial frame named the preview target, said its keys \
                 stay local, and reported the frame painted: {initial_request_kinds:?}"
            ));
        }
        for (placement_event_index, placement_confirmation_event) in
            placement_confirmation_events.into_iter().enumerate()
        {
            producer_sender
                .send(build_input_incoming(
                    placement_confirmation_event,
                    Instant::now(),
                ))
                .map_err(|send_error| send_error.to_string())?;
            if placement_mode_lifetime == PlacementModeLifetime::UntilDragEnds
                && placement_event_index == 0
                && !wait_for_draw_count(&producer_draw_count, 2)
            {
                return quit_with(String::from("the dragged target was not painted"));
            }
        }

        let placement_request = match request_receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(placement_request) => placement_request,
            Err(request_error) => return quit_with(request_error.to_string()),
        };
        let IpcRequestKind::ConfirmPanePlacement {
            command_id,
            source_pane_id: confirmed_source_pane_id,
            placement_target: confirmed_placement_target,
            expected_placed_tab_layout: confirmed_placed_tab_layout,
            fired_action: confirmed_fired_action,
        } = placement_request.request_kind
        else {
            return quit_with(String::from("the placement input confirmed no placement"));
        };
        let is_expected_request = placement_request.request_id == FIRST_POST_ATTACH_REQUEST_ID + 3
            && confirmed_source_pane_id == source_pane_id
            && confirmed_placement_target == producer_placement_target
            && confirmed_placed_tab_layout == expected_placed_tab_layout
            && confirmed_fired_action == expected_fired_action;
        committed_frame
            .client_snapshot
            .last_applied_placement_command_id = Some(command_id);
        producer_sender
            .send(Incoming::Painted {
                connection_index: INITIAL_CONNECTION_INDEX,
                received_painted_frame: Box::new(
                    build_received_painted_frame_with_placement_preview(
                        committed_frame,
                        PlacementPreview::Available(Box::new(committed_placement_snapshot)),
                    ),
                ),
            })
            .map_err(|send_error| send_error.to_string())?;
        if !wait_for_draw_count(&producer_draw_count, expected_draw_count) {
            return quit_with(String::from("the committed frame was not drawn"));
        }
        producer_sender
            .send(build_session_event_incoming(SessionEvent::Detached))
            .map_err(|send_error| send_error.to_string())?;
        Ok((is_expected_request, command_id))
    });
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut terminal_mode_bytes = Vec::new();
    let attachment_ending = run_attachment(
        &build_local_home(),
        session_id,
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut terminal_mode_bytes,
        incoming_sender,
        incoming_receiver,
        None,
    );
    let (is_expected_request, command_id) = producer_thread
        .join()
        .expect("the frame producer finished")
        .expect("the attachment confirmed and painted the placement");

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    let is_placement_mode_kept = placement_mode_lifetime == PlacementModeLifetime::UntilCancelled
        && should_stay_in_pane_placement_mode_after_placement;
    assert_eq!(
        terminal_mode_bytes,
        if is_placement_mode_kept {
            b"\x1b[>1s".as_slice()
        } else {
            b"\x1b[>1s\x1b[>0s".as_slice()
        }
    );
    assert!(
        is_expected_request,
        "the placement input confirms the pane swap with the tab its preview draws after it"
    );
    assert_eq!(
        draw_count.load(Ordering::Relaxed),
        expected_draw_count,
        "the frame, the confirmation, and the committed layout each draw once, without resize"
    );
    assert!(!client.is_placement_confirmation_pending());
    let shown_placement_presentation = screen
        .shown_viewer_paint
        .as_ref()
        .and_then(|viewer_paint| viewer_paint.placement_presentation.as_ref());
    if is_placement_mode_kept {
        assert_eq!(
            shown_placement_presentation.map(|placement_presentation| (
                placement_presentation.source_pane_id,
                placement_presentation.source_message.full_text.as_str()
            )),
            Some((source_pane_id, "Moving pane: choose a destination"))
        );
        assert!(client.is_placement_mode_active());
        assert_eq!(
            client.placement_state.placement_mode_lifetime,
            PlacementModeLifetime::UntilCancelled
        );
    } else {
        assert_eq!(shown_placement_presentation, None);
        assert!(client.placement_state.placement_mode.is_none());
    }
    let shown_render_snapshot = screen
        .last_snapshot
        .as_ref()
        .expect("the accepted frame remains on the screen");
    assert_eq!(
        shown_render_snapshot
            .client_snapshot
            .last_applied_placement_command_id,
        Some(command_id)
    );
    assert_eq!(
        shown_render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[0]
            .outer_rect,
        target_outer_rect
    );
    assert_eq!(
        shown_render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[1]
            .outer_rect,
        source_outer_rect
    );
}

#[test]
fn placement_presentation_describes_both_swap_destinations() {
    let mut client = build_test_client();
    let mut render_snapshot =
        build_render_snapshot(&build_received_painted_frame(build_test_painted_frame()));
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    render_snapshot.session_snapshot.tabs_metadata = vec![TabMetadata {
        tab_id: active_tab_id,
        tab_name: String::from("main"),
        tab_index: 0,
        is_active: true,
        has_waiting_pane: false,
        pane_name: None,
        pane_folder: None,
    }];
    let build_pane_snapshot = |pane_id, pane_title| PaneSnapshot {
        pane_id,
        hyperlink_pane_number: None,
        hyperlinks: Vec::new(),
        pane_name: Some(String::from(pane_title)),
        pane_folder: None,
        cursor_snapshot: CursorSnapshot {
            row_index: 0,
            column_index: 0,
            is_visible: false,
            is_blinking: false,
            shape: None,
        },
        terminal_grid_view: None,
        image_placement_snapshots: Vec::new(),
        is_reverse_video: false,
        mouse_tracking: MouseTracking::Off,
        is_alternate_scroll_enabled: false,
        is_on_alternate_screen: false,
        view_top_row_index: 0,
        selection_spans: None,
        has_selection: false,
        scrollback_metadata: ScrollbackMetadata {
            retained_line_count: 0,
        },
        is_waiting: false,
        input_sequences: None,
    };
    render_snapshot.pane_snapshots = vec![
        build_pane_snapshot(source_pane_id, "/home/user/project"),
        build_pane_snapshot(target_pane_id, "nvim"),
    ];

    client.set_frame_view(
        active_tab_id,
        Some(source_pane_id),
        Some(source_pane_id),
        vec![active_tab_id],
    );
    crate::tests::hold_placement_snapshot(
        &mut client,
        build_side_by_side_placement_snapshot(source_pane_id, target_pane_id, active_tab_id),
    );
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: Some(TiledPlacementTarget::Swap { target_pane_id }),
        pending_placement_command_id: None,
    });

    let placement_presentation = build_pane_placement_presentation(&client, &render_snapshot)
        .expect("the pane placement has a visible preview");
    assert_eq!(
        placement_presentation.source_message.full_text,
        "Moving pane will land here"
    );
    assert_eq!(
        placement_presentation.source_message.compact_text,
        "Moving pane"
    );
    assert_eq!(placement_presentation.source_pane_id, source_pane_id);
    assert_eq!(placement_presentation.target_pane_ids, vec![target_pane_id]);
    assert_eq!(
        placement_presentation
            .target_message
            .as_ref()
            .map(|pane_message| pane_message.full_text.as_str()),
        Some("Other pane will move here")
    );
    assert_eq!(
        placement_presentation
            .target_message
            .as_ref()
            .map(|pane_message| pane_message.compact_text),
        Some("Other pane")
    );
    assert_eq!(
        placement_presentation
            .target_message
            .as_ref()
            .and_then(|pane_message| pane_message.detail_text.as_deref()),
        Some("Into the moving pane's old place")
    );
}

#[test]
fn placement_presentation_describes_a_stack_target_and_names_the_tab_a_floating_pane_docks_into() {
    let mut client = build_test_client();
    let mut render_snapshot =
        build_render_snapshot(&build_received_painted_frame(build_test_painted_frame()));
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    render_snapshot.session_snapshot.tabs_metadata = vec![TabMetadata {
        tab_id: active_tab_id,
        tab_name: String::from("main"),
        tab_index: 0,
        is_active: true,
        has_waiting_pane: false,
        pane_name: None,
        pane_folder: None,
    }];
    client.set_frame_view(
        active_tab_id,
        Some(source_pane_id),
        Some(source_pane_id),
        vec![active_tab_id],
    );
    let mut placement_snapshot =
        build_side_by_side_placement_snapshot(source_pane_id, target_pane_id, active_tab_id);
    crate::tests::hold_placement_snapshot(&mut client, placement_snapshot.clone());
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: Some(TiledPlacementTarget::Stack { target_pane_id }),
        pending_placement_command_id: None,
    });
    let expected_target_message = Some(PanePlacementMessage {
        full_text: "Other pane will stack behind it".to_string(),
        compact_text: "Other pane",
        detail_text: None,
    });

    let placement_presentation = build_pane_placement_presentation(&client, &render_snapshot)
        .expect("the pane placement has a visible preview");
    assert_eq!(
        placement_presentation.source_message,
        PanePlacementMessage {
            full_text: "Moving pane will open in this stack".to_string(),
            compact_text: "Moving pane",
            detail_text: Some("Enter to place · Esc to cancel".to_string()),
        }
    );
    assert_eq!(placement_presentation.target_pane_ids, vec![target_pane_id]);
    assert_eq!(
        placement_presentation.target_message,
        expected_target_message
    );

    // A floating source has no tab of its own: the text names the tab it
    // docks into.
    float_placement_source_pane(&mut placement_snapshot);
    crate::tests::hold_placement_snapshot(&mut client, placement_snapshot);
    if let Some(placement_mode) = client.placement_state.placement_mode.as_mut() {
        placement_mode.source_tab_id = None;
    }
    let placement_presentation = build_pane_placement_presentation(&client, &render_snapshot)
        .expect("the pane placement has a visible preview");
    assert_eq!(
        placement_presentation.source_message.detail_text.as_deref(),
        Some("In tab 1")
    );
    assert_eq!(
        placement_presentation.target_message,
        expected_target_message
    );
}

#[test]
fn placement_presentation_names_group_tab_and_cross_tab_results() {
    let mut client = build_test_client();
    let mut render_snapshot =
        build_render_snapshot(&build_received_painted_frame(build_test_painted_frame()));
    let source_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let destination_tab_id = TabId::new();
    let source_pane_id = PaneId::new();
    let first_target_pane_id = PaneId::new();
    let second_target_pane_id = PaneId::new();
    render_snapshot
        .session_snapshot
        .tabs_metadata
        .push(TabMetadata {
            tab_id: destination_tab_id,
            tab_name: "logs".to_string(),
            tab_index: 1,
            is_active: false,
            has_waiting_pane: false,
            pane_name: None,
            pane_folder: None,
        });
    client.set_frame_view(
        source_tab_id,
        Some(source_pane_id),
        Some(source_pane_id),
        vec![source_tab_id, destination_tab_id],
    );
    let mut placement_snapshot =
        crate::tests::build_test_placement_snapshot(source_pane_id, source_tab_id, source_tab_id);
    placement_snapshot.destination_tab_snapshot = None;
    placement_snapshot.swap_tab_sizes.clear();
    for target_pane_id in [first_target_pane_id, second_target_pane_id] {
        let mut target_slot = get_source_tab_snapshot_mut(&mut placement_snapshot)
            .tab_snapshot
            .layout_area
            .pane_slots[0]
            .clone();
        target_slot.pane_id = target_pane_id;
        get_source_tab_snapshot_mut(&mut placement_snapshot)
            .tab_snapshot
            .layout_area
            .pane_slots
            .push(target_slot);
    }
    crate::tests::hold_placement_snapshot(&mut client, placement_snapshot);
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(source_tab_id),
        destination_tab_id: source_tab_id,
        placement_direction: Direction::Down,
        placement_target: Some(TiledPlacementTarget::Split {
            destination_tab_id: source_tab_id,
            anchor: PanePlacementAnchor::Group(vec![first_target_pane_id, second_target_pane_id]),
            direction: Direction::Down,
        }),
        pending_placement_command_id: None,
    });
    let group_presentation =
        build_pane_placement_presentation(&client, &render_snapshot).expect("group preview");
    assert_eq!(
        group_presentation.target_pane_ids,
        vec![first_target_pane_id, second_target_pane_id]
    );
    assert_eq!(
        group_presentation.source_message.full_text,
        "Moving pane will insert below"
    );
    assert_eq!(
        group_presentation.source_message.compact_text,
        "Moving pane"
    );
    assert_eq!(
        group_presentation
            .target_message
            .as_ref()
            .map(|pane_message| pane_message.full_text.as_str()),
        Some("Other panes will make room below")
    );
    assert_eq!(
        group_presentation
            .target_message
            .as_ref()
            .map(|pane_message| pane_message.compact_text),
        Some("Other panes")
    );
    assert_eq!(
        group_presentation.source_message.detail_text.as_deref(),
        Some("Enter to place · Esc to cancel")
    );

    client.begin_placement_drag(Point { column: 1, row: 1 }, false);
    let dragged_presentation =
        build_pane_placement_presentation(&client, &render_snapshot).expect("drag preview");
    assert_eq!(
        dragged_presentation.source_message.detail_text.as_deref(),
        Some("Release to place · Esc to cancel")
    );
    client.placement_state.placement_drag = None;

    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("placement mode")
        .placement_target = Some(TiledPlacementTarget::Split {
        destination_tab_id: source_tab_id,
        anchor: PanePlacementAnchor::Tab,
        direction: Direction::Right,
    });
    let tab_presentation =
        build_pane_placement_presentation(&client, &render_snapshot).expect("whole-tab preview");
    assert_eq!(
        tab_presentation.target_pane_ids,
        vec![first_target_pane_id, second_target_pane_id]
    );
    assert_eq!(
        tab_presentation
            .target_message
            .as_ref()
            .map(|pane_message| pane_message.full_text.as_str()),
        Some("Other panes will make room to the right")
    );

    let mut cross_tab_snapshot = crate::tests::build_test_placement_snapshot(
        source_pane_id,
        source_tab_id,
        destination_tab_id,
    );
    let cross_tab_target_pane_id = crate::tests::get_destination_pane_id(&cross_tab_snapshot);
    get_source_tab_snapshot_mut(&mut cross_tab_snapshot)
        .tab_snapshot
        .tab_name = "work".to_string();
    crate::tests::hold_placement_snapshot(&mut client, cross_tab_snapshot);
    let placement_mode = client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("placement mode");
    placement_mode.destination_tab_id = destination_tab_id;
    placement_mode.placement_target = Some(TiledPlacementTarget::Swap {
        target_pane_id: cross_tab_target_pane_id,
    });
    let cross_tab_presentation =
        build_pane_placement_presentation(&client, &render_snapshot).expect("cross-tab preview");
    assert_eq!(
        cross_tab_presentation.target_pane_ids,
        vec![cross_tab_target_pane_id]
    );
    assert_eq!(
        cross_tab_presentation.source_message.detail_text.as_deref(),
        Some("Other pane takes the old place in this tab")
    );
}

#[test]
fn placement_presentation_names_the_sessions_refusal_of_the_selected_target() {
    let mut client = build_test_client();
    let mut render_snapshot =
        build_render_snapshot(&build_received_painted_frame(build_test_painted_frame()));
    let source_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let destination_tab_id = TabId::new();
    let source_pane_id = PaneId::new();
    render_snapshot.session_snapshot.tabs_metadata = vec![
        TabMetadata {
            tab_id: source_tab_id,
            tab_name: "main".to_string(),
            tab_index: 0,
            is_active: true,
            has_waiting_pane: false,
            pane_name: None,
            pane_folder: None,
        },
        TabMetadata {
            tab_id: destination_tab_id,
            tab_name: "logs".to_string(),
            tab_index: 1,
            is_active: false,
            has_waiting_pane: false,
            pane_name: None,
            pane_folder: None,
        },
    ];
    client.set_frame_view(
        source_tab_id,
        Some(source_pane_id),
        Some(source_pane_id),
        vec![source_tab_id, destination_tab_id],
    );
    let placement_snapshot = crate::tests::build_test_placement_snapshot(
        source_pane_id,
        source_tab_id,
        destination_tab_id,
    );
    let target_pane_id = crate::tests::get_destination_pane_id(&placement_snapshot);
    crate::tests::hold_placement_snapshot(&mut client, placement_snapshot);
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(source_tab_id),
        destination_tab_id,
        placement_direction: Direction::Right,
        placement_target: Some(TiledPlacementTarget::Split {
            destination_tab_id,
            anchor: PanePlacementAnchor::Pane(target_pane_id),
            direction: Direction::Right,
        }),
        pending_placement_command_id: None,
    });
    let placement_preview = Arc::clone(
        client
            .find_held_placement_preview()
            .expect("the preview is held"),
    );
    let placement_target = client
        .get_placement_target()
        .cloned()
        .expect("a target is selected");
    let mut build_refused_presentation = |placement_refusal: PlacementPreviewError| {
        client.placement_state.placement_target_outcome = Some(PlacementTargetOutcome {
            placement_preview: Arc::clone(&placement_preview),
            placement_target: placement_target.clone(),
            placed_preview: Err(placement_refusal),
        });
        build_pane_placement_presentation(&client, &render_snapshot)
            .expect("the pane placement has a visible preview")
    };
    let build_expected_presentation =
        |full_text: &str, compact_text: &'static str| PanePlacementPresentation {
            source_pane_id,
            target_pane_ids: vec![target_pane_id],
            source_message: PanePlacementMessage {
                full_text: "Moving pane cannot go there".to_string(),
                compact_text: "Moving pane",
                detail_text: Some("Choose another place · Esc to cancel".to_string()),
            },
            target_message: Some(PanePlacementMessage {
                full_text: full_text.to_string(),
                compact_text,
                detail_text: Some("Choose another place · Esc to cancel".to_string()),
            }),
        };

    assert_eq!(
        build_refused_presentation(PlacementPreviewError::NoRoom {
            tab_id: destination_tab_id
        }),
        build_expected_presentation("No room for this pane in tab 2", "No room")
    );
    assert_eq!(
        build_refused_presentation(PlacementPreviewError::NoRoom {
            tab_id: source_tab_id
        }),
        build_expected_presentation("No room for the panes left in tab 1", "No room")
    );
    assert_eq!(
        build_refused_presentation(PlacementPreviewError::NoDestinationTabSize),
        build_expected_presentation("No room to show tab 2", "No room")
    );
    assert_eq!(
        build_refused_presentation(PlacementPreviewError::UnpreviewedTarget),
        build_expected_presentation("This place is not available", "Not available")
    );
}

#[test]
fn a_viewer_only_refresh_waits_for_a_frame_after_resize() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    let terminal_buffer_before_refresh = screen.paint_driver.backend.buffer().clone();

    client.set_viewport_size(Size {
        column_count: 100,
        row_count: 30,
    });
    client.set_link_status(LinkStatus::Redialing(Reconnecting {
        attempt: 1,
        retry_in_seconds: Some(1),
    }));
    screen.refresh(&mut client, Some(active_tab_id));

    assert_eq!(
        screen.paint_driver.backend.buffer(),
        &terminal_buffer_before_refresh
    );
    assert_eq!(screen.committed_regions.viewport_size, TEST_VIEWPORT_SIZE);
}

/// The hint bar of what the screen last drew: the bottom row, trailing blanks
/// removed.
fn get_hint_row(screen: &Screen<TestBackend>) -> String {
    let screen_buffer = screen.paint_driver.backend.buffer();
    let column_count = screen_buffer.area.width as usize;
    screen_buffer
        .content()
        .chunks(column_count)
        .last()
        .expect("a drawn frame has at least one row")
        .iter()
        .map(|buffer_cell| buffer_cell.symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// The first chord of a multi-chord binding the built-in normal mode carries:
/// one press that opens a sequence and sends nothing.
fn get_sequence_opener(client: &Client) -> KeyChord {
    client
        .keymap_catalog
        .build_frame_hints(client.get_lock_mode(), false, false)
        .hint_bindings
        .iter()
        .find(|hint_binding| hint_binding.key_sequence.list_chords().len() > 1)
        .expect("the built-in normal mode binds at least one multi-chord sequence")
        .key_sequence
        .list_chords()[0]
}

#[test]
fn the_frame_that_locks_the_client_draws_the_locked_hint_bar() {
    // The first draw leaves the viewer in normal mode. The second is the frame
    // that locks it, and its own paint lists the locked bindings.
    let mut client = build_test_client();
    let mut screen = build_test_screen();

    screen
        .draw_painted_frame(
            &mut client,
            Box::new(build_test_painted_frame_with_lock_mode(LockMode::Normal)),
        )
        .expect("paint");
    let normal_hint_row = get_hint_row(&screen);

    screen
        .draw_painted_frame(
            &mut client,
            Box::new(build_test_painted_frame_with_lock_mode(LockMode::Locked)),
        )
        .expect("paint");
    let locked_hint_row = get_hint_row(&screen);

    assert_eq!(
        locked_hint_row,
        format!(
            "{:<77}[?]",
            " Ctrl +  l Unlock  g Mouse Select  q Quit  Alt +  v Upload Clipboard Image"
        )
    );
    assert_ne!(normal_hint_row, locked_hint_row);
}

#[test]
fn a_frame_moves_the_viewer_to_the_mode_it_reports() {
    let mut client = build_test_client();
    assert_eq!(client.get_lock_mode(), LockMode::Normal);

    client.apply_render_snapshot(&build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame_with_lock_mode(LockMode::Locked),
    )));

    assert_eq!(client.get_lock_mode(), LockMode::Locked);
}

#[test]
fn a_prefix_key_draws_its_breadcrumb_once_when_its_hint_deadline_passes() {
    // A frame is drawn, then a key opens a sequence after it. The key draws
    // nothing. The end-of-pass input timers judge the hint deadline: one
    // millisecond before it nothing is drawn, at it the breadcrumb is drawn
    // once, and no request goes up.
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let painted_frame = build_test_painted_frame_with_lock_mode(LockMode::Normal);
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();
    let which_key_delay = client.keymap_catalog.get_which_key_delay();

    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    let drawn_hint_row = get_hint_row(&screen);

    let sequence_opener_chord = get_sequence_opener(&client);
    let key_read_at = Instant::now();
    assert_eq!(
        client.resolve_key(sequence_opener_chord, build_input_read_stamp(key_read_at)),
        KeyOutcome::Pending
    );
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
        None,
        "the key draws nothing"
    );

    assert_eq!(
        expire_input_timers(
            &mut client,
            &mut uplink,
            None,
            &mut sent_border_moves,
            &mut pending_mouse_actions,
            key_read_at + which_key_delay - Duration::from_millis(1),
        ),
        ControlFlow::Continue(())
    );
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
        None,
        "one millisecond before the hint deadline nothing is drawn"
    );
    assert_eq!(get_hint_row(&screen), drawn_hint_row);

    assert_eq!(
        expire_input_timers(
            &mut client,
            &mut uplink,
            None,
            &mut sent_border_moves,
            &mut pending_mouse_actions,
            key_read_at + which_key_delay,
        ),
        ControlFlow::Continue(())
    );
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
        Some(active_tab_id),
        "the hint deadline draws the breadcrumb"
    );
    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .map(|viewer_paint| viewer_paint.pending_key_sequence.clone()),
        Some(Some(KeySequence::from(sequence_opener_chord)))
    );
    // The breadcrumb view opens with the chord that was pressed and ends with
    // the arrow that separates it from the chords continuing it.
    let breadcrumb_hint_row = get_hint_row(&screen);
    assert_ne!(breadcrumb_hint_row, drawn_hint_row);
    assert!(
        breadcrumb_hint_row.contains(" ▶ "),
        "the bar draws the open sequence: {breadcrumb_hint_row}"
    );
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
        None,
        "the breadcrumb is drawn once"
    );
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_shortcut_completed_within_the_which_key_delay_draws_no_breadcrumb() {
    // `<C-p> n` typed 299 ms apart fires `core:new-pane` before the hint
    // deadline. The hint bar keeps the face it had, and no pass draws for the
    // sequence.
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let painted_frame = build_test_painted_frame_with_lock_mode(LockMode::Normal);
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    let which_key_delay = client.keymap_catalog.get_which_key_delay();
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    let drawn_hint_row = get_hint_row(&screen);
    let key_read_at = Instant::now();

    assert_eq!(
        client.resolve_key(
            KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p')),
            build_input_read_stamp(key_read_at)
        ),
        KeyOutcome::Pending
    );
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
        None
    );
    assert_eq!(
        client.resolve_key(
            build_plain_chord('n'),
            build_input_read_stamp(key_read_at + which_key_delay - Duration::from_millis(1))
        ),
        KeyOutcome::Fire(build_core_fired_action("new-pane"))
    );
    assert_eq!(
        client.expire_key_sequence(key_read_at + which_key_delay),
        None
    );

    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
        None
    );
    assert_eq!(get_hint_row(&screen), drawn_hint_row);
}

#[test]
fn a_pointer_moved_after_a_frame_in_one_pass_still_draws_the_new_hover() {
    // The same batch order with a mouse move: the pane under the pointer is the
    // viewer's own, and the frame drawn before the move does not carry it.
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let second_pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(PaneId::new()),
        build_plain_mouse_pane(second_pane_id),
    ]);
    let painted_mouse_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&mouse_frame),
        )
        .expect("paint");
    let active_tab_id = painted_mouse_frame.client_snapshot.active_tab_id;
    let hovered_pane_id_before = painted_mouse_frame.viewer_chrome.hovered_pane_id;

    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(get_content_cell(&painted_mouse_frame, 1)),
        &painted_mouse_frame,
        Instant::now(),
    );
    screen.refresh(&mut client, Some(active_tab_id));

    assert_eq!(hovered_pane_id_before, None);
    assert_eq!(
        screen
            .shown_viewer_paint
            .as_ref()
            .map(|viewer_paint| viewer_paint.chrome.hovered_pane_id),
        Some(Some(second_pane_id)),
        "the screen records the hover it just drew"
    );
}

#[test]
fn a_pointer_moving_along_a_top_border_repaints_only_when_the_handle_changes() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(PaneId::new())]);
    let painted_mouse_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&mouse_frame),
        )
        .expect("paint");
    let active_tab_id = painted_mouse_frame.client_snapshot.active_tab_id;

    // The pane's top border is screen row 1, and its handle cells are columns
    // 1 to 3: the title, the title again, the handle, the handle again, and
    // the title.
    let is_repainted_by_motion: Vec<bool> = [10, 20, 2, 3, 30]
        .into_iter()
        .map(|screen_column| {
            handle_mouse_and_update_pointer_hover(
                &mut client,
                build_mouse_motion(Point {
                    column: screen_column,
                    row: 1,
                }),
                &painted_mouse_frame,
                Instant::now(),
            );
            screen.refresh(&mut client, Some(active_tab_id)).is_some()
        })
        .collect();

    assert_eq!(is_repainted_by_motion, [true, false, true, false, true]);
}

#[test]
fn each_painted_mouse_frame_carries_the_viewer_chrome_it_was_painted_with() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let second_pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(PaneId::new()),
        build_plain_mouse_pane(second_pane_id),
    ]);

    let drawn_mouse_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&mouse_frame),
        )
        .expect("paint");
    let active_tab_id = drawn_mouse_frame.client_snapshot.active_tab_id;
    assert_eq!(
        Some(drawn_mouse_frame.viewer_chrome.clone()),
        screen
            .shown_viewer_paint
            .as_ref()
            .map(|viewer_paint| viewer_paint.chrome.clone())
    );
    assert_eq!(
        drawn_mouse_frame.viewer_chrome.active_input_mode,
        Some(LockMode::Normal)
    );

    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(get_content_cell(&drawn_mouse_frame, 1)),
        &drawn_mouse_frame,
        Instant::now(),
    );
    let refreshed_mouse_frame = screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the hover repaints");

    assert_eq!(
        Some(refreshed_mouse_frame.viewer_chrome.clone()),
        screen
            .shown_viewer_paint
            .as_ref()
            .map(|viewer_paint| viewer_paint.chrome.clone())
    );
    assert_eq!(
        refreshed_mouse_frame.viewer_chrome.hovered_pane_id,
        Some(second_pane_id)
    );
}

#[test]
fn a_frame_that_splits_the_pane_under_the_resting_pointer_draws_the_new_pane_hovered() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let first_pane_id = PaneId::new();
    let second_pane_id = PaneId::new();
    let one_pane_frame = build_mouse_frame(&[build_plain_mouse_pane(first_pane_id)]);
    let split_frame = build_mouse_frame_on_tab_of(
        build_mouse_frame(&[
            build_plain_mouse_pane(first_pane_id),
            build_plain_mouse_pane(second_pane_id),
        ]),
        &one_pane_frame,
    );
    let active_tab_id = one_pane_frame.client_snapshot.active_tab_id;
    // Row 15 is content of the one pane, and content of the second band after
    // the split.
    let resting_cell = Point {
        column: 10,
        row: 15,
    };
    let painted_one_pane_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&one_pane_frame),
        )
        .expect("paint");
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(resting_cell),
        &painted_one_pane_frame,
        Instant::now(),
    );
    let hovered_pane_id_before_split = screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the hover repaints")
        .viewer_chrome
        .hovered_pane_id;

    let painted_split_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&split_frame),
        )
        .expect("paint");

    assert_eq!(hovered_pane_id_before_split, Some(first_pane_id));
    assert_eq!(
        painted_split_frame.viewer_chrome.hovered_pane_id,
        Some(second_pane_id)
    );
    assert_eq!(
        resolve_hit_region(painted_split_frame.build_frame_layout(), resting_cell),
        HitRegion::PaneContent {
            pane_id: second_pane_id
        },
        "a press at the pointer cell lands on the tinted pane"
    );
}

#[test]
fn a_frame_that_closes_the_pane_under_the_resting_pointer_draws_its_grown_neighbor_hovered() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let upper_pane_id = PaneId::new();
    let two_pane_frame = build_mouse_frame(&[
        build_plain_mouse_pane(upper_pane_id),
        build_plain_mouse_pane(PaneId::new()),
    ]);
    let one_pane_frame = build_mouse_frame_on_tab_of(
        build_mouse_frame(&[build_plain_mouse_pane(upper_pane_id)]),
        &two_pane_frame,
    );
    let painted_two_pane_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&two_pane_frame),
        )
        .expect("paint");
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(get_content_cell(&painted_two_pane_frame, 1)),
        &painted_two_pane_frame,
        Instant::now(),
    );

    let painted_one_pane_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&one_pane_frame),
        )
        .expect("paint");

    assert_eq!(
        painted_one_pane_frame.viewer_chrome.hovered_pane_id,
        Some(upper_pane_id)
    );
}

#[test]
fn a_tray_that_a_key_opens_over_the_resting_pointer_repaints_with_no_pane_hovered() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true, false]);
    let tiled_pane_id = mouse_frame.mouse_panes[0].pane_id;
    let active_tab_id = mouse_frame.client_snapshot.active_tab_id;
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    // `(20, 5)` is content of the tiled pane, and a tile of the open tray.
    let tray_tile_cell = Point { column: 20, row: 5 };
    let painted_mouse_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&mouse_frame),
        )
        .expect("paint");
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(tray_tile_cell),
        &painted_mouse_frame,
        Instant::now(),
    );
    let hovered_pane_id_before_tray = screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the hover repaints")
        .viewer_chrome
        .hovered_pane_id;

    client.apply_client_action(
        ClientActionKind::ToggleFloatingPaneTray,
        Some(&painted_mouse_frame),
    );
    let tray_mouse_frame = screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the open tray repaints");

    assert_eq!(hovered_pane_id_before_tray, Some(tiled_pane_id));
    assert_eq!(tray_mouse_frame.viewer_chrome.hovered_pane_id, None);
}

#[test]
fn a_rejected_paint_puts_back_the_hover_its_frame_found() {
    let mut client = build_test_client();
    let mut screen = Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size(TEST_VIEWPORT_SIZE),
        TEST_VIEWPORT_SIZE,
    );
    let first_pane_id = PaneId::new();
    let one_pane_frame = build_mouse_frame(&[build_plain_mouse_pane(first_pane_id)]);
    let split_frame = build_mouse_frame_on_tab_of(
        build_mouse_frame(&[
            build_plain_mouse_pane(first_pane_id),
            build_plain_mouse_pane(PaneId::new()),
        ]),
        &one_pane_frame,
    );
    let active_tab_id = one_pane_frame.client_snapshot.active_tab_id;
    let resting_cell = Point {
        column: 10,
        row: 15,
    };
    let painted_one_pane_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&one_pane_frame),
        )
        .expect("paint");
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(resting_cell),
        &painted_one_pane_frame,
        Instant::now(),
    );
    screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the hover repaints");
    screen.paint_driver.backend.should_fail_draw = true;

    assert_eq!(
        screen.draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&split_frame)
        ),
        None
    );
    assert_eq!(
        client
            .build_viewer_chrome(
                active_tab_id,
                &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
            )
            .hovered_pane_id,
        Some(first_pane_id)
    );
}

#[test]
fn a_rejected_refresh_paint_puts_back_the_hover_it_replaced() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true, false]);
    let tiled_pane_id = mouse_frame.mouse_panes[0].pane_id;
    let active_tab_id = mouse_frame.client_snapshot.active_tab_id;
    let mut client = build_test_client();
    let mut screen = Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size(TEST_VIEWPORT_SIZE),
        TEST_VIEWPORT_SIZE,
    );
    // `(20, 5)` is content of the tiled pane, and a tile of the open tray.
    let tray_tile_cell = Point { column: 20, row: 5 };
    let painted_mouse_frame = screen
        .draw_snapshot(
            &mut client,
            build_render_snapshot_from_mouse_frame(&mouse_frame),
        )
        .expect("paint");
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(tray_tile_cell),
        &painted_mouse_frame,
        Instant::now(),
    );
    screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the hover repaints");
    client.apply_client_action(
        ClientActionKind::ToggleFloatingPaneTray,
        Some(&painted_mouse_frame),
    );
    screen.paint_driver.backend.should_fail_draw = true;

    assert_eq!(screen.refresh(&mut client, Some(active_tab_id)), None);
    assert_eq!(
        client
            .build_viewer_chrome(
                active_tab_id,
                &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
            )
            .hovered_pane_id,
        Some(tiled_pane_id)
    );

    screen.paint_driver.backend.should_fail_draw = false;
    assert_eq!(
        screen
            .refresh(&mut client, Some(active_tab_id))
            .expect("the open tray repaints")
            .viewer_chrome
            .hovered_pane_id,
        None
    );
}

#[test]
fn the_attach_loop_finds_the_hover_after_each_mouse_event_it_answers() {
    let upper_pane_id = PaneId::new();
    let lower_pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[
        build_plain_mouse_pane(upper_pane_id),
        build_plain_mouse_pane(lower_pane_id),
    ]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: build_mouse_motion(get_content_cell(&mouse_frame, 1)),
                }],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        client
            .build_viewer_chrome(
                mouse_frame.client_snapshot.active_tab_id,
                &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
            )
            .hovered_pane_id,
        Some(lower_pane_id)
    );
}

#[test]
fn a_pass_without_viewer_changes_skips_terminal_draw() {
    let mut client = build_test_client();
    let draw_count = Arc::new(AtomicUsize::new(0));
    let mut screen = Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size_with_draw_count(
            TEST_VIEWPORT_SIZE,
            Arc::clone(&draw_count),
        ),
        TEST_VIEWPORT_SIZE,
    );
    let painted_frame = build_test_painted_frame_with_lock_mode(LockMode::Normal);
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;

    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    assert_eq!(draw_count.load(Ordering::Relaxed), 1);
    let shown_viewer_paint = screen.shown_viewer_paint.clone();

    assert_eq!(screen.refresh(&mut client, Some(active_tab_id)), None);

    assert_eq!(draw_count.load(Ordering::Relaxed), 1);
    assert_eq!(screen.shown_viewer_paint, shown_viewer_paint);
}

#[test]
fn attachment_skips_a_redraw_after_paste_when_viewer_paint_is_unchanged() {
    let draw_count = Arc::new(AtomicUsize::new(0));
    let mut screen = Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size_with_draw_count(
            TEST_VIEWPORT_SIZE,
            Arc::clone(&draw_count),
        ),
        TEST_VIEWPORT_SIZE,
    );
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let producer_sender = incoming_sender.clone();
    let producer_draw_count = Arc::clone(&draw_count);
    let producer_thread = thread::spawn(move || {
        producer_sender
            .send(Incoming::Painted {
                connection_index: INITIAL_CONNECTION_INDEX,
                received_painted_frame: Box::new(build_received_painted_frame(
                    build_test_painted_frame(),
                )),
            })
            .expect("the attachment loop accepts the initial frame");
        assert!(
            wait_for_draw_count(&producer_draw_count, 1),
            "the initial frame reaches the terminal"
        );
        assert_eq!(
            request_receiver
                .recv_timeout(Duration::from_secs(5))
                .map(|paint_report| paint_report.request_kind),
            Ok(IpcRequestKind::PaintedUpdate { update_sequence: 1 }),
            "the pass that paints the frame reports it painted"
        );
        producer_sender
            .send(build_input_incoming(
                RuntimeEvent::HostPaste {
                    client_id,
                    pasted_text: String::from("viewer input"),
                },
                Instant::now(),
            ))
            .expect("the attachment loop accepts the paste");
        let paste_request = request_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the paste reaches the session");
        assert_eq!(
            paste_request.request_kind,
            IpcRequestKind::Paste {
                pasted_text: String::from("viewer input"),
                painted_input_pane_moved_by_others_count: 0,
                input_sequence: None,
            }
        );
        producer_sender
            .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
            .expect("the attachment loop accepts the terminal end");
    });
    let attachment_ending = run_attachment(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );
    producer_thread.join().expect("the producer finished");

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(draw_count.load(Ordering::Relaxed), 1);
}

#[test]
fn a_release_owed_outside_a_mouse_event_leaves_in_the_next_round() {
    let pane_id = PaneId::new();
    let mut client = build_client_capturing_left_press(pane_id);
    // Placement mode opening from a key ends the capture this way.
    client.end_held_mouse_gestures();

    // No frame is painted in the pass.
    let (attachment_ending, first_request_kind) = run_attachment_until_first_request(
        &mut client,
        &mut build_test_screen(),
        build_session_event_incoming(SessionEvent::Pong),
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::Mouse(vec![WireMouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Release(MouseButton::Left),
            modifier_flags: BindingModifierFlags::NONE,
            pane_local_cell: Point { column: 1, row: 1 },
        }])),
        "the program that saw the press gets its release in the first pass's round"
    );
}

/// The notification center is open and pane placement mode previews pane
/// `source_pane_id` into the active tab, and the session was told both. A
/// frame with every pane suppressed and an unavailable preview is rejected by
/// the terminal and waits. The next pass paints it, which closes the center
/// and ends placement mode, and that pass reports both.
#[test]
fn a_frame_painted_on_retry_reports_the_local_modes_it_ended_in_the_same_pass() {
    let draw_count = Arc::new(AtomicUsize::new(0));
    let mut screen = Screen::from_backend_and_viewport_size(
        FailingBackend::from_terminal_size_with_draw_count(
            TEST_VIEWPORT_SIZE,
            Arc::clone(&draw_count),
        ),
        TEST_VIEWPORT_SIZE,
    );
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let source_pane_id = PaneId::new();
    let mut no_room_frame = build_test_painted_frame();
    let active_tab_id = no_room_frame.client_snapshot.active_tab_id;
    no_room_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .is_every_pane_suppressed = true;
    client.notification_history.open_notification_center(true);
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    screen.paint_driver.backend.should_fail_draw = true;
    assert_eq!(
        screen.draw_painted_frame_with_placement_preview(
            &mut client,
            Box::new(no_room_frame),
            Some(Arc::new(PlacementPreview::Unavailable {
                source_pane_id,
                destination_tab_id: active_tab_id,
            })),
        ),
        None,
        "the backend rejects the frame"
    );
    screen.paint_driver.backend.should_fail_draw = false;
    let rejected_draw_count = draw_count.load(Ordering::Relaxed);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_placement_preview_target = Some(PanePlacementPreviewTarget {
        source_pane_id,
        destination_tab_id: active_tab_id,
    });
    uplink.is_sent_viewer_local_input_mode_on = true;
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let producer_sender = incoming_sender.clone();
    let producer_draw_count = Arc::clone(&draw_count);
    let producer_thread = thread::spawn(move || {
        producer_sender
            .send(build_session_event_incoming(SessionEvent::Pong))
            .expect("the attachment loop accepts the pong");
        let is_waiting_frame_drawn =
            wait_for_draw_count(&producer_draw_count, rejected_draw_count + 1);
        producer_sender
            .send(build_session_event_incoming(SessionEvent::Detached))
            .expect("the attachment loop accepts the detach");
        is_waiting_frame_drawn
    });

    let attachment_ending = run_attachment(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );

    assert!(
        producer_thread.join().expect("the producer finished"),
        "the pass after the rejection paints the waiting frame"
    );
    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(client.placement_state.placement_mode, None);
    assert_eq!(
        request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect::<Vec<_>>(),
        vec![
            IpcRequestKind::SetPanePlacementPreview {
                placement_target: None,
            },
            IpcRequestKind::SetViewerLocalInputMode {
                is_viewer_local_input_mode_on: false,
            },
        ],
        "the pass that paints the frame reports the modes that frame ended"
    );
}

/// Run an attachment for `client` with `screen`, while a producer sends
/// `first_incoming`, reads the first request the loop writes, and then
/// ends the terminal. Returns how the attachment ended and the kind of that
/// first request, or the wait that ran out after 5 seconds.
fn run_attachment_until_first_request(
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    first_incoming: Incoming,
) -> (
    AttachmentEnding,
    Result<IpcRequestKind, mpsc::RecvTimeoutError>,
) {
    run_attachment_until_first_request_with_opener(
        &build_local_home(),
        client,
        screen,
        vec![first_incoming],
        false,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        |_| true,
    )
}

fn is_open_on_viewer_answer(request_kind: &IpcRequestKind) -> bool {
    matches!(request_kind, IpcRequestKind::OpenOnViewerAnswer { .. })
}

fn is_clipboard_read_answer(request_kind: &IpcRequestKind) -> bool {
    matches!(request_kind, IpcRequestKind::ClipboardReadAnswer { .. })
}

fn run_attachment_until_first_request_with_opener(
    home: &Home,
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    incoming_events: Vec<Incoming>,
    can_server_act_on_viewer: bool,
    open_viewer_targets: viewer_open_request::ViewerOpenTargetOpener,
    first_request_is_wanted: fn(&IpcRequestKind) -> bool,
) -> (
    AttachmentEnding,
    Result<IpcRequestKind, mpsc::RecvTimeoutError>,
) {
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent.can_server_act_on_viewer = can_server_act_on_viewer;
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let producer_sender = incoming_sender.clone();
    let producer_thread = thread::spawn(move || {
        for incoming_event in incoming_events {
            producer_sender
                .send(incoming_event)
                .expect("the attachment loop accepts the incoming event");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let first_request = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match request_receiver.recv_timeout(remaining) {
                Ok(request) if first_request_is_wanted(&request.request_kind) => {
                    break Ok(request.request_kind)
                }
                Ok(_) => {}
                Err(error) => break Err(error),
            }
        };
        producer_sender
            .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
            .expect("the attachment loop accepts the terminal end");
        first_request
    });
    let attachment_ending = run_attachment_with_host_tools(
        home,
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        client,
        screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
        open_viewer_targets,
        None,
        refuse_every_host_read,
    );
    let first_request_kind = producer_thread.join().expect("the producer finished");
    (attachment_ending, first_request_kind)
}

/// A client whose left press in `pane_id`, a pane that reports drags, is
/// still captured at pane cell `(1, 1)`.
fn build_client_capturing_left_press(pane_id: PaneId) -> Client {
    let mouse_frame = build_mouse_frame(&[MousePane {
        mouse_tracking: MouseTracking::ButtonMotion,
        ..build_plain_mouse_pane(pane_id)
    }]);
    let mut client = build_test_client();
    client.handle_mouse(
        build_mouse_press(get_content_cell(&mouse_frame, 0)),
        &mouse_frame,
        Instant::now(),
    );
    client
}

#[test]
fn a_painted_frame_that_no_longer_draws_a_captured_pane_sends_its_release() {
    let pane_id = PaneId::new();
    let mut client = build_client_capturing_left_press(pane_id);

    // The painted frame draws only panes of its own, not `pane_id`.
    let (attachment_ending, first_request_kind) = run_attachment_until_first_request(
        &mut client,
        &mut build_test_screen(),
        Incoming::Painted {
            connection_index: INITIAL_CONNECTION_INDEX,
            received_painted_frame: Box::new(build_received_painted_frame(
                build_test_painted_frame(),
            )),
        },
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::Mouse(vec![WireMouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Release(MouseButton::Left),
            modifier_flags: BindingModifierFlags::NONE,
            pane_local_cell: Point { column: 1, row: 1 },
        }])),
        "the pass that paints the frame sends the release, with no mouse event"
    );
}

#[test]
fn a_viewer_open_request_without_permission_is_refused_as_denied() {
    let target = ViewerOpenTarget::Url {
        url: "https://example.com".to_string(),
    };
    let (attachment_ending, first_request_kind) = run_attachment_until_first_request(
        &mut build_test_client(),
        &mut build_test_screen(),
        build_session_event_incoming(SessionEvent::OpenOnViewerRequested {
            open_on_viewer_request_id: 41,
            pane_id: PaneId::new(),
            targets: vec![target.clone()],
            options: ViewerOpenOptions::default(),
        }),
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::OpenOnViewerAnswer {
            open_on_viewer_request_id: 41,
            outcome: ViewerOpenOutcome::Refused {
                failed_target: target,
                refusal: ViewerOpenRefusal::Denied,
            },
        })
    );
}

#[test]
fn a_viewer_open_request_with_permission_is_answered_with_the_opened_outcome() {
    let target = ViewerOpenTarget::Url {
        url: "https://example.com".to_string(),
    };
    let (attachment_ending, first_request_kind) = run_attachment_until_first_request_with_opener(
        &build_remote_home(),
        &mut build_test_client(),
        &mut build_test_screen(),
        vec![build_session_event_incoming(
            SessionEvent::OpenOnViewerRequested {
                open_on_viewer_request_id: 41,
                pane_id: PaneId::new(),
                targets: vec![target],
                options: ViewerOpenOptions::default(),
            },
        )],
        true,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        is_open_on_viewer_answer,
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::OpenOnViewerAnswer {
            open_on_viewer_request_id: 41,
            outcome: ViewerOpenOutcome::Opened,
        })
    );
}

#[test]
fn a_viewer_open_answer_from_another_connection_is_discarded() {
    let mut client = build_test_client();
    let (attachment_ending, first_request_kind) = run_attachment_until_first_request_with_opener(
        &build_remote_home(),
        &mut client,
        &mut build_test_screen(),
        vec![
            Incoming::ViewerOpenFinished {
                connection_index: INITIAL_CONNECTION_INDEX + 1,
                open_on_viewer_request_id: 41,
                outcome: ViewerOpenOutcome::Opened,
                trust_failure_detail: None,
            },
            build_session_event_incoming(SessionEvent::ClipboardReadRequested {
                clipboard_read_request_id: 19,
                pane_id: PaneId::new(),
            }),
        ],
        false,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        is_clipboard_read_answer,
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::ClipboardReadAnswer {
            clipboard_read_request_id: 19,
            outcome: ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied,
            },
        })
    );
}

#[test]
fn a_clipboard_read_request_is_refused_as_not_read() {
    let (attachment_ending, first_request_kind) = run_attachment_until_first_request_with_opener(
        &build_remote_home(),
        &mut build_test_client(),
        &mut build_test_screen(),
        vec![build_session_event_incoming(
            SessionEvent::ClipboardReadRequested {
                clipboard_read_request_id: 19,
                pane_id: PaneId::new(),
            },
        )],
        false,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        is_clipboard_read_answer,
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::ClipboardReadAnswer {
            clipboard_read_request_id: 19,
            outcome: ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied,
            },
        })
    );
}

/// Run an attachment to a local session that reads `incoming_events`, then
/// `SessionEvent::Detached`, with `host_clipboard_writer`. Returns the bytes the
/// loop wrote to its terminal outside a painted frame.
fn run_attachment_for_clipboard_copies(
    incoming_events: Vec<Incoming>,
    host_clipboard_writer: Option<clipboard_copy::HostClipboardWriter>,
) -> Vec<u8> {
    let (request_sender, _request_receiver) = mpsc::channel();
    let viewer_consent = build_test_uplink(request_sender).sent_viewer_consent;
    run_attachment_for_host_writes(
        incoming_events,
        host_clipboard_writer,
        &build_local_home(),
        viewer_consent,
        build_test_client(),
    )
}

/// Run an attachment to the session of `home` with `client`, whose uplink
/// last sent `viewer_consent`, while the loop reads `incoming_events` and
/// then a detach, on a machine whose clipboard `host_clipboard_writer` writes.
/// Returns the bytes written to the terminal.
fn run_attachment_for_host_writes(
    incoming_events: Vec<Incoming>,
    host_clipboard_writer: Option<clipboard_copy::HostClipboardWriter>,
    home: &Home,
    viewer_consent: ViewerConsent,
    mut client: Client,
) -> Vec<u8> {
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = viewer_consent;
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    for incoming_event in incoming_events {
        incoming_sender
            .send(incoming_event)
            .expect("the channel holds the event");
    }
    incoming_sender
        .send(build_session_event_incoming(SessionEvent::Detached))
        .expect("the channel holds the detach");
    let mut terminal_bytes = Vec::new();

    let attachment_ending = run_attachment_with_host_tools(
        home,
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut build_test_screen(),
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut terminal_bytes,
        incoming_sender,
        incoming_receiver,
        None,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        host_clipboard_writer,
        refuse_every_host_read,
    );

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    terminal_bytes
}

/// The consent of a terminal that shows system notifications, lets the
/// server act on its machine when `can_server_act_on_viewer`, and takes the
/// copies of programs when `can_server_write_clipboard`.
fn build_host_write_consent(
    can_server_act_on_viewer: bool,
    can_server_write_clipboard: bool,
) -> ViewerConsent {
    ViewerConsent {
        can_server_act_on_viewer,
        should_auto_forward_ports: false,
        can_server_write_clipboard,
        should_show_system_notifications: true,
    }
}

/// The event of the host write `host_write_bytes`.
fn build_host_write_incoming(host_write_bytes: &[u8]) -> Incoming {
    build_session_event_incoming(SessionEvent::HostWrite {
        host_write_bytes: host_write_bytes.to_vec(),
    })
}

/// The event of the person's copy of `copied_bytes` for the `Copy` command
/// `copy_request_id`, to the clipboard `c`.
fn build_own_copy_incoming(copied_bytes: &[u8], copy_request_id: u64) -> Incoming {
    build_session_event_incoming(SessionEvent::ClipboardCopyRequested {
        pane_id: PaneId::new(),
        clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
        copied_bytes: copied_bytes.to_vec(),
        copy_request_id: Some(copy_request_id),
    })
}

#[test]
fn a_host_write_that_is_no_relayed_notification_reaches_no_terminal() {
    let terminal_bytes = run_attachment_for_host_writes(
        vec![
            build_host_write_incoming(b"\x1b]52;c;aGk=\x1b\\"),
            build_host_write_incoming(b"\x1b]9;done\x07"),
            build_host_write_incoming(b"\x1b[2J"),
        ],
        None,
        &build_remote_home(),
        build_host_write_consent(true, true),
        build_test_client(),
    );

    assert_eq!(terminal_bytes, b"");
}

#[test]
fn a_relayed_notification_from_another_machine_needs_allow_remote_actions_and_a_withdrawal_does_not(
) {
    let notification_bytes = b"\x1b]9;done\x1b\\";
    let withdrawal_bytes = b"\x1b]99;i=koshi-1:p=close;\x1b\\";
    let host_write_events = || {
        vec![
            build_host_write_incoming(notification_bytes),
            build_host_write_incoming(withdrawal_bytes),
        ]
    };

    let denied_bytes = run_attachment_for_host_writes(
        host_write_events(),
        None,
        &build_remote_home(),
        build_host_write_consent(false, true),
        build_test_client(),
    );
    let allowed_bytes = run_attachment_for_host_writes(
        host_write_events(),
        None,
        &build_remote_home(),
        build_host_write_consent(true, true),
        build_test_client(),
    );
    let mut notifications_off_consent = build_host_write_consent(true, true);
    notifications_off_consent.should_show_system_notifications = false;
    let notifications_off_bytes = run_attachment_for_host_writes(
        host_write_events(),
        None,
        &build_local_home(),
        notifications_off_consent,
        build_test_client(),
    );

    assert_eq!(denied_bytes, withdrawal_bytes);
    assert_eq!(
        allowed_bytes,
        [&notification_bytes[..], withdrawal_bytes].concat()
    );
    assert_eq!(notifications_off_bytes, withdrawal_bytes);
}

#[test]
fn a_copy_that_names_no_copy_command_of_this_terminal_follows_allow_clipboard_writes() {
    let mut client = build_test_client();
    let copy_request_id = client.create_copy_request_id();

    let terminal_bytes = run_attachment_for_host_writes(
        vec![
            build_own_copy_incoming(b"mine", copy_request_id),
            build_own_copy_incoming(b"again", copy_request_id),
            build_own_copy_incoming(b"never", copy_request_id + 5),
            build_clipboard_copy_incoming("c", b"program"),
        ],
        None,
        &build_remote_home(),
        build_host_write_consent(true, false),
        client,
    );

    assert_eq!(terminal_bytes, b"\x1b]52;c;bWluZQ==\x07");
}

/// The event of a copy of `copied_bytes` for `clipboard_targets`.
fn build_clipboard_copy_incoming(clipboard_targets: &str, copied_bytes: &[u8]) -> Incoming {
    build_session_event_incoming(SessionEvent::ClipboardCopyRequested {
        pane_id: PaneId::new(),
        clipboard_targets: ClipboardTargets::from_target_bytes(clipboard_targets.as_bytes()),
        copied_bytes: copied_bytes.to_vec(),
        copy_request_id: None,
    })
}

/// The event of one part of a copy, `copied_bytes`.
fn build_clipboard_copy_part_incoming(copied_bytes: &[u8]) -> Incoming {
    build_session_event_incoming(SessionEvent::ClipboardCopyPart {
        copied_bytes: copied_bytes.to_vec(),
    })
}

#[test]
fn copy_parts_and_the_copy_that_ends_them_go_out_as_one_osc_52() {
    let terminal_bytes = run_attachment_for_clipboard_copies(
        vec![
            build_clipboard_copy_part_incoming(b"he"),
            build_clipboard_copy_part_incoming(b"ll"),
            build_clipboard_copy_incoming("c", b"o"),
            build_clipboard_copy_incoming("p", b"hello"),
        ],
        None,
    );

    assert_eq!(
        terminal_bytes,
        b"\x1b]52;c;aGVsbG8=\x07\x1b]52;p;aGVsbG8=\x07"
    );
}

#[test]
fn a_host_write_reaches_the_terminal_unchanged_and_leaves_the_held_copy_parts() {
    let terminal_bytes = run_attachment_for_host_writes(
        vec![
            build_clipboard_copy_part_incoming(b"hel"),
            build_host_write_incoming(b"\x1b]9;done\x1b\\"),
            build_clipboard_copy_incoming("c", b"lo"),
        ],
        None,
        &build_local_home(),
        build_host_write_consent(false, true),
        build_test_client(),
    );

    assert_eq!(terminal_bytes, b"\x1b]9;done\x1b\\\x1b]52;c;aGVsbG8=\x07");
}

#[test]
fn a_copy_right_before_the_detach_is_written_before_the_attachment_ends() {
    static WRITTEN_TEXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record_slow_write(copied_text: &str, _write_deadline: Instant) -> bool {
        thread::sleep(Duration::from_millis(100));
        WRITTEN_TEXTS
            .lock()
            .expect("written texts")
            .push(copied_text.to_owned());
        true
    }

    let terminal_bytes = run_attachment_for_clipboard_copies(
        vec![
            build_clipboard_copy_part_incoming(b"hel"),
            build_clipboard_copy_incoming("c", b"lo"),
        ],
        Some(record_slow_write),
    );

    assert_eq!(terminal_bytes, b"");
    assert_eq!(*WRITTEN_TEXTS.lock().expect("written texts"), ["hello"]);
}

#[test]
fn a_copy_whose_write_fails_right_before_the_detach_goes_out_as_osc_52() {
    let terminal_bytes = run_attachment_for_clipboard_copies(
        vec![build_clipboard_copy_incoming("c", b"hello")],
        Some(|_, _| false),
    );

    assert_eq!(terminal_bytes, b"\x1b]52;c;aGVsbG8=\x07");
}

/// Run an attachment to a local session while the loop reads a copy of
/// `héllo`, then clipboard read request 23, on a machine whose clipboard
/// `host_clipboard_writer` writes and `host_clipboard_reader` reads. Returns the
/// first clipboard read answer, or the wait that ran out after
/// `answer_wait_duration`.
fn run_clipboard_read_after_copy(
    host_clipboard_writer: clipboard_copy::HostClipboardWriter,
    host_clipboard_reader: clipboard_read_request::HostClipboardReader,
    answer_wait_duration: Duration,
) -> Result<IpcRequestKind, mpsc::RecvTimeoutError> {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    for incoming_event in [
        build_clipboard_copy_incoming("c", "héllo".as_bytes()),
        build_session_event_incoming(SessionEvent::ClipboardReadRequested {
            clipboard_read_request_id: 23,
            pane_id: PaneId::new(),
        }),
    ] {
        incoming_sender
            .send(incoming_event)
            .expect("the channel holds the event");
    }
    let producer_sender = incoming_sender.clone();
    let producer_thread = thread::spawn(move || {
        let answer_deadline = Instant::now() + answer_wait_duration;
        let first_answer = loop {
            let remaining_duration = answer_deadline.saturating_duration_since(Instant::now());
            match request_receiver.recv_timeout(remaining_duration) {
                Ok(ipc_request) if is_clipboard_read_answer(&ipc_request.request_kind) => {
                    break Ok(ipc_request.request_kind)
                }
                Ok(_) => {}
                Err(wait_error) => break Err(wait_error),
            }
        };
        producer_sender
            .send(build_session_event_incoming(SessionEvent::Detached))
            .expect("the attachment loop accepts the detach");
        first_answer
    });

    let attachment_ending = run_attachment_with_host_tools(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut build_test_screen(),
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        Some(host_clipboard_writer),
        host_clipboard_reader,
    );

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    producer_thread.join().expect("the producer finished")
}

#[test]
fn a_read_right_after_a_copy_waits_for_its_write_and_is_answered_with_no_question() {
    static HOST_CLIPBOARD: Mutex<String> = Mutex::new(String::new());
    fn write_slowly(copied_text: &str, _write_deadline: Instant) -> bool {
        thread::sleep(Duration::from_millis(100));
        *HOST_CLIPBOARD.lock().expect("host clipboard") = copied_text.to_owned();
        true
    }

    let first_answer = run_clipboard_read_after_copy(
        write_slowly,
        |_, _| ClipboardReadOutcome::Text {
            clipboard_text: HOST_CLIPBOARD.lock().expect("host clipboard").clone(),
        },
        Duration::from_secs(10),
    );

    assert_eq!(
        first_answer,
        Ok(IpcRequestKind::ClipboardReadAnswer {
            clipboard_read_request_id: 23,
            outcome: ClipboardReadOutcome::Text {
                clipboard_text: "héllo".to_string(),
            },
        })
    );
}

#[test]
fn a_read_of_a_text_the_session_did_not_copy_is_not_answered_before_the_person_answers() {
    let first_answer = run_clipboard_read_after_copy(
        |_, _| true,
        |_, _| ClipboardReadOutcome::Text {
            clipboard_text: "a password".to_string(),
        },
        Duration::from_secs(1),
    );

    assert_eq!(first_answer, Err(mpsc::RecvTimeoutError::Timeout));
}

#[test]
fn a_new_connection_drops_the_copy_parts_of_the_connection_before_it() {
    let (joined_answer, mut session_connection) = build_joined_answer(ClientId::new());
    for session_event in [
        SessionEvent::ClipboardCopyRequested {
            pane_id: PaneId::new(),
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"hello".to_vec(),
            copy_request_id: None,
        },
        SessionEvent::Detached,
    ] {
        session_connection
            .send(&session_event)
            .expect("the new connection holds the event");
    }

    let terminal_bytes = run_attachment_for_clipboard_copies(
        vec![
            build_clipboard_copy_part_incoming(b"old"),
            build_session_event_incoming(SessionEvent::Restarting),
            joined_answer,
        ],
        None,
    );

    assert_eq!(terminal_bytes, b"\x1b]52;c;aGVsbG8=\x07");
}

#[test]
fn a_clipboard_write_that_ends_while_the_link_is_down_is_settled() {
    let mut viewer = TestViewerWithoutLink::new();
    let mut clipboard_read_requests = clipboard_read_request::ClipboardReadRequests::new(
        viewer.incoming_sender.clone(),
        refuse_every_host_read,
    );
    let (copy_sender, copy_receiver) = build_incoming_channel();
    let mut clipboard_copies =
        clipboard_copy::ClipboardCopies::new(copy_sender, Some(|_, _| false));
    let mut terminal_bytes = Vec::new();
    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"c"),
        b"hello".to_vec(),
    );
    let write_ended_event = copy_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the worker wakes the loop");
    let quit_event = viewer.build_key_press_event(build_quit_chord());
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    let reconnect_outcome = viewer.run_without_link_with_clipboard(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        vec![write_ended_event, quit_event],
        attempt_rejoin,
        &mut uplink,
        &mut terminal_bytes,
        &mut clipboard_read_requests,
        &mut clipboard_copies,
    );

    assert_eq!(
        reconnect_outcome.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert_eq!(terminal_bytes, b"\x1b]52;c;aGVsbG8=\x07");
    assert!(!clipboard_copies.is_writing());
}

#[test]
fn a_frame_committed_at_the_end_of_a_pass_sends_the_release_it_ended_in_that_pass() {
    let pane_id = PaneId::new();
    let mut client = build_client_capturing_left_press(pane_id);
    // A frame that waits to be committed. The end of the first pass commits it.
    let mut screen = build_test_screen();
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame(),
    )));

    let (attachment_ending, first_request_kind) = run_attachment_until_first_request(
        &mut client,
        &mut screen,
        build_session_event_incoming(SessionEvent::Pong),
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::Mouse(vec![WireMouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Release(MouseButton::Left),
            modifier_flags: BindingModifierFlags::NONE,
            pane_local_cell: Point { column: 1, row: 1 },
        }])),
        "the release joins the round of the pass whose end committed the frame"
    );
}

#[test]
fn a_failed_shift_mouse_request_ends_the_attachment() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id: pane_id,
        source_tab_id: Some(tab_id),
        destination_tab_id: tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
    assert!(client.is_placement_mode_active());

    let mut screen = build_test_screen();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    incoming_sender
        .send(build_input_incoming(
            RuntimeEvent::HostPaste {
                client_id,
                pasted_text: String::from("discarded while placing"),
            },
            Instant::now(),
        ))
        .expect("the attachment loop accepts the input");
    let mut terminal_mode_bytes: &mut [u8] = &mut [];

    let attachment_ending = run_attachment(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut terminal_mode_bytes,
        incoming_sender,
        incoming_receiver,
        None,
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
}

#[test]
fn a_screen_with_no_frame_yet_draws_nothing() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();

    screen.refresh(&mut client, None);
    screen.refresh(&mut client, Some(TabId::new()));

    assert_eq!(screen.shown_viewer_paint, None);
    assert_eq!(screen.last_snapshot, None);
}

#[test]
fn locking_the_client_moves_what_the_viewer_paints() {
    let mut client = build_test_client();
    let locked_render_snapshot = build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame_with_lock_mode(LockMode::Locked),
    ));
    let active_tab_id = locked_render_snapshot.client_snapshot.active_tab_id;
    let paint_before_lock = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &locked_render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );

    client.apply_render_snapshot(&locked_render_snapshot);

    let paint_after_lock = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &locked_render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );
    assert_eq!(paint_before_lock.lock_mode, LockMode::Normal);
    assert_eq!(paint_after_lock.lock_mode, LockMode::Locked);
    assert_ne!(paint_after_lock, paint_before_lock);
}

#[test]
fn a_config_reading_that_changes_a_layer_moves_what_the_viewer_paints() {
    let mut client = build_test_client();
    let render_snapshot = build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame_with_lock_mode(LockMode::Normal),
    ));
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let paint_before_reading =
        ViewerPaint::from_client(&client, active_tab_id, &render_snapshot, &committed_regions);

    let _ = client.apply_reloaded_config_reading(crate::tests::build_viewer_config_reading(
        Some(koshi_config::layer::PartialKoshiConfig {
            mouse: Some(koshi_config::layer::PartialMouseConfig {
                scroll_line_count: Some(7),
                ..koshi_config::layer::PartialMouseConfig::default()
            }),
            ..koshi_config::layer::PartialKoshiConfig::default()
        }),
        None,
        None,
    ));

    let paint_after_reading =
        ViewerPaint::from_client(&client, active_tab_id, &render_snapshot, &committed_regions);
    assert_eq!(paint_before_reading.config_revision, 0);
    assert_eq!(paint_after_reading.config_revision, 1);
    assert_ne!(paint_after_reading, paint_before_reading);
}

#[test]
fn opening_a_key_sequence_moves_what_the_viewer_paints_at_its_hint_deadline() {
    // An opened sequence reaches no session, and no frame comes back. Until
    // its hint deadline `ViewerPaint` stays as it was. From the deadline on,
    // `ViewerPaint` carries the sequence, and the hint bar draws it as a
    // breadcrumb.
    let mut client = build_test_client();
    let render_snapshot = build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame_with_lock_mode(LockMode::Normal),
    ));
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let sequence_opener_chord = get_sequence_opener(&client);
    let which_key_delay = client.keymap_catalog.get_which_key_delay();
    let paint_before_key_sequence = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );
    let key_read_at = Instant::now();

    assert_eq!(
        client.resolve_key(sequence_opener_chord, build_input_read_stamp(key_read_at)),
        KeyOutcome::Pending
    );
    let paint_during_which_key_delay = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );
    client.expire_key_sequence(key_read_at + which_key_delay);
    let paint_after_hint_deadline = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );

    assert_eq!(paint_before_key_sequence.pending_key_sequence, None);
    assert_eq!(paint_during_which_key_delay, paint_before_key_sequence);
    assert_eq!(
        paint_after_hint_deadline.pending_key_sequence,
        Some(KeySequence::from(sequence_opener_chord))
    );
    assert_ne!(paint_after_hint_deadline, paint_before_key_sequence);
}

#[test]
fn dialing_again_moves_what_the_viewer_paints() {
    // No frame arrives while the link is down. A moved `ViewerPaint` fires the
    // repaint that draws the `RECONNECTING` tag.
    let mut client = build_test_client();
    let render_snapshot = build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame_with_lock_mode(LockMode::Normal),
    ));
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let paint_before_reconnect = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );

    let reconnecting = Reconnecting {
        attempt: 1,
        retry_in_seconds: Some(5),
    };
    client.set_link_status(LinkStatus::Redialing(reconnecting));

    let paint_after_reconnect = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &render_snapshot,
        &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0),
    );
    assert_eq!(
        paint_before_reconnect.chrome.link_status,
        LinkStatus::Linked
    );
    assert_eq!(
        paint_after_reconnect.chrome.link_status,
        LinkStatus::Redialing(reconnecting)
    );
    assert_ne!(paint_after_reconnect, paint_before_reconnect);
}

/// A test viewer that drew one frame and lost its link, with the loop's channel
/// it reads and the cell-size query it answers.
pub(super) struct TestViewerWithoutLink {
    pub(super) client: Client,
    screen: Screen<TestBackend>,
    /// The mouse frame of the one frame `screen` drew.
    pub(super) mouse_frame: MouseFrame,
    cell_size_query: terminal::CellSizeQuery,
    incoming_sender: mpsc::SyncSender<Incoming>,
    incoming_receiver: mpsc::Receiver<Incoming>,
    /// Dials the server again, or `None` for a viewer that does not.
    attempt_redial: Option<AttemptRejoin>,
}

impl TestViewerWithoutLink {
    /// A [`build_test_client`] viewer that drew one [`build_test_painted_frame`],
    /// with no cell-size reply pending.
    pub(super) fn new() -> Self {
        let mut client = build_test_client();
        let mut screen = build_test_screen();
        let mouse_frame = screen
            .draw_painted_frame(&mut client, Box::new(build_test_painted_frame()))
            .expect("paint");
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        TestViewerWithoutLink {
            client,
            screen,
            mouse_frame,
            cell_size_query: terminal::CellSizeQuery::from_current_measurement(None, false, false),
            incoming_sender,
            incoming_receiver,
            attempt_redial: None,
        }
    }

    /// Put `incoming_event` on the loop's channel.
    fn queue_incoming_event(&self, incoming_event: Incoming) {
        self.incoming_sender
            .send(incoming_event)
            .expect("the loop's channel takes it");
    }

    /// `key_chord` pressed on this viewer's terminal.
    pub(super) fn build_key_press_event(&self, key_chord: KeyChord) -> Incoming {
        build_input_incoming(
            RuntimeEvent::KeyInput {
                client_id: self.client.get_client_id(),
                key_input: crate::tests::build_key_input_for_chord(key_chord),
            },
            Instant::now(),
        )
    }

    /// Run [`run_without_link`] for `link_recovery`, reading `leftover_events`
    /// first, with `attempt_rejoin` as every attempt and an uplink whose queue
    /// nobody reads. Returns the joined session and the input held for it: none
    /// once the hold overflowed.
    fn run_without_link(
        &mut self,
        link_recovery: LinkRecovery,
        leftover_events: Vec<Incoming>,
        attempt_rejoin: AttemptRejoin,
    ) -> Result<(JoinedSession, Vec<HeldInput>), AttachmentEnding> {
        let (request_sender, _request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        self.run_without_link_on_uplink(link_recovery, leftover_events, attempt_rejoin, &mut uplink)
    }

    /// [`Self::run_without_link`] on `uplink`.
    pub(super) fn run_without_link_on_uplink(
        &mut self,
        link_recovery: LinkRecovery,
        leftover_events: Vec<Incoming>,
        attempt_rejoin: AttemptRejoin,
        uplink: &mut Uplink,
    ) -> Result<(JoinedSession, Vec<HeldInput>), AttachmentEnding> {
        let mut clipboard_read_requests = clipboard_read_request::ClipboardReadRequests::new(
            self.incoming_sender.clone(),
            refuse_every_host_read,
        );
        let mut clipboard_copies =
            clipboard_copy::ClipboardCopies::new(self.incoming_sender.clone(), None);
        self.run_without_link_with_clipboard(
            link_recovery,
            leftover_events,
            attempt_rejoin,
            uplink,
            &mut Vec::new(),
            &mut clipboard_read_requests,
            &mut clipboard_copies,
        )
    }

    /// [`Self::run_without_link_on_uplink`] with the caller's terminal,
    /// clipboard read requests and clipboard copies.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_without_link_with_clipboard(
        &mut self,
        link_recovery: LinkRecovery,
        leftover_events: Vec<Incoming>,
        attempt_rejoin: AttemptRejoin,
        uplink: &mut Uplink,
        terminal_writer: &mut Vec<u8>,
        clipboard_read_requests: &mut clipboard_read_request::ClipboardReadRequests,
        clipboard_copies: &mut clipboard_copy::ClipboardCopies,
    ) -> Result<(JoinedSession, Vec<HeldInput>), AttachmentEnding> {
        uplink.is_linked = false;
        uplink.start_offline_hold();
        let joined_session = run_without_link(
            &build_local_home(),
            link_recovery,
            leftover_events,
            &attempt_rejoin,
            self.attempt_redial.as_ref(),
            None,
            &mut self.client,
            &mut self.screen,
            Some(&self.mouse_frame),
            uplink,
            terminal_writer,
            &mut self.cell_size_query,
            clipboard_read_requests,
            clipboard_copies,
            &self.incoming_sender,
            &self.incoming_receiver,
        )?;
        let held_inputs = uplink
            .offline_hold
            .take()
            .map_or_else(Vec::new, |offline_hold| offline_hold.held_inputs);
        Ok((joined_session, held_inputs))
    }
}

/// `<C-q>`, the chord the built-in keymap binds to `core:quit` in normal and
/// locked mode.
pub(super) fn build_quit_chord() -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('q'))
}

/// `character` typed with no modifier.
pub(crate) fn build_plain_chord(character: char) -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char(character))
}

/// `<C-l>`, the chord the built-in keymap binds to `core:lock` in normal mode
/// and to `core:unlock` in locked mode.
fn build_lock_chord() -> KeyChord {
    KeybindingsConfig::RESERVED_UNLOCK
}

/// The `core:` action named `action_name`.
fn build_test_action_reference(action_name: &str) -> ActionReference {
    ActionReference::from_core_action_name(action_name).expect("the action name is valid")
}

/// `<Tab>`, the key the built-in keymap binds to `core:next-tab` in normal
/// mode and passes to the pane in locked mode.
fn build_tab_chord() -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Tab))
}

/// The `SetLockMode` command a lock binding sends: `is_locked` for
/// `is_locked`, naming no client.
pub(super) fn build_expected_lock_command(is_locked: bool) -> Command {
    Command::SetLockMode(LockModeArgs {
        is_locked,
        client_id: None,
    })
}

/// An attempt that adds one to the returned count each time it runs and
/// answers unreachable.
pub(super) fn build_counted_attempt() -> (AttemptRejoin, Arc<AtomicUsize>) {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counted_attempt_count = Arc::clone(&attempt_count);
    let attempt_rejoin: AttemptRejoin = Arc::new(move |_: &AtomicBool| {
        counted_attempt_count.fetch_add(1, Ordering::SeqCst);
        RejoinAnswer::Unreachable(CliError::IpcUnavailable {
            detail: String::from("connection refused"),
        })
    });
    (attempt_rejoin, attempt_count)
}

/// How long an attempt from [`build_blocked_attempt`] waits for its release: 10
/// seconds.
const BLOCKED_ATTEMPT_WAIT_DURATION: Duration = Duration::from_secs(10);

/// An attempt that reports its start on the returned receiver, then waits
/// until the returned sender is dropped or [`BLOCKED_ATTEMPT_WAIT_DURATION`]
/// passes, and answers unreachable.
fn build_blocked_attempt() -> (AttemptRejoin, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (attempt_start_sender, attempt_start_receiver) = mpsc::channel::<()>();
    let (attempt_release_sender, attempt_release_receiver) = mpsc::channel::<()>();
    let attempt_release_receiver = Mutex::new(attempt_release_receiver);
    let attempt_rejoin: AttemptRejoin = Arc::new(move |_: &AtomicBool| {
        let _ = attempt_start_sender.send(());
        let _ = attempt_release_receiver
            .lock()
            .expect("the release outlives every panic")
            .recv_timeout(BLOCKED_ATTEMPT_WAIT_DURATION);
        RejoinAnswer::Unreachable(CliError::IpcUnavailable {
            detail: String::from("the test released the attempt"),
        })
    });
    (
        attempt_rejoin,
        attempt_start_receiver,
        attempt_release_sender,
    )
}

/// A session that `client_id` joined on a fresh local connection, and the
/// session end of that connection.
pub(super) fn build_joined_session(client_id: ClientId) -> (JoinedSession, Connection) {
    let (session_connection, reader, writer) = build_test_event_stream();
    let session_id = SessionId::new();
    let joined_session = JoinedSession {
        reader,
        writer,
        connection_token: ConnectionToken::from_secret(NEW_CONNECTION_TOKEN),
        transfer_ticket: None,
        attach_viewer_consent: ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        attach_answer: SessionAttachAnswer {
            held_panes: Vec::new(),
            client_origin: ClientOrigin::Local { is_same_user: true },
            session_os_family: OsFamily::Windows,
            client_id,
            session_id,
            resume_token: None,
            notification_queue: build_fixed_epoch_notification_queue(
                NotificationQueueOwner::Session(session_id),
            ),
            last_taken_request_id: None,
            session_uptime: None,
        },
        attach_answered_at: MachineUptime::read(),
        local_address: None,
        server_access: None,
    };
    (joined_session, session_connection)
}

/// The end of an attempt that no newer one took the place of.
fn build_attempt_end(rejoin_answer: RejoinAnswer) -> Incoming {
    Incoming::RejoinAttemptEnded {
        rejoin_answer,
        is_superseded: Arc::new(AtomicBool::new(false)),
    }
}

/// An attempt answer that joined `client_id` to a session on a fresh local
/// connection, and the session end of that connection.
pub(super) fn build_joined_answer(client_id: ClientId) -> (Incoming, Connection) {
    let (joined_session, session_connection) = build_joined_session(client_id);
    let joined_answer = build_attempt_end(RejoinAnswer::Joined(Box::new(
        JoinedSessionGuard::from_joined_session(joined_session),
    )));
    (joined_answer, session_connection)
}

/// Read the `Leaving { is_returning: true }` request that a join the loop did
/// not take sends, then the close of its connection, from `session_connection`.
fn assert_joined_connection_leaves_then_closes(session_connection: &mut Connection) {
    assert_eq!(
        session_connection
            .recv::<IpcRequest>()
            .expect("the joined connection says it leaves"),
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Leaving { is_returning: true },
        }
    );
    let Err(IpcError::Disconnected) = session_connection.recv::<IpcRequest>() else {
        panic!("the joined connection closes after it says it leaves");
    };
}

/// The `RECONNECTING` tag in the tabline the screen last drew, from
/// `RECONNECTING` through its closing parenthesis, or `None` when the tabline
/// carries no tag.
fn find_drawn_reconnecting_tag(screen: &Screen<TestBackend>) -> Option<String> {
    let tabline_text = find_drawn_tabline_text(screen);
    let tag_start_index = tabline_text.find("RECONNECTING")?;
    let tag_byte_count = tabline_text[tag_start_index..].find(')')? + 1;
    Some(tabline_text[tag_start_index..tag_start_index + tag_byte_count].to_string())
}

/// The text of the top row `screen` drew last: its tabline.
fn find_drawn_tabline_text(screen: &Screen<TestBackend>) -> String {
    let screen_buffer = screen.paint_driver.backend.buffer();
    let column_count = screen_buffer.area.width as usize;
    screen_buffer
        .content()
        .chunks(column_count)
        .next()
        .expect("a drawn frame has at least one row")
        .iter()
        .map(|buffer_cell| buffer_cell.symbol())
        .collect::<String>()
}

/// Bind `key_sequence` to `core:quit` in `client`'s normal mode, on top of the
/// built-in keymap.
fn bind_quit_in_normal_mode(client: &mut Client, key_sequence: KeySequence) {
    bind_core_actions_in_normal_mode(client, &[(key_sequence, "quit")], None);
}

/// Bind each `(key sequence, core action name)` of `key_bindings` in
/// `client`'s normal mode, over the built-in keymap, with a chord timeout of
/// `chord_timeout_ms` when it is given and the built-in one otherwise.
fn bind_core_actions_in_normal_mode(
    client: &mut Client,
    key_bindings: &[(KeySequence, &str)],
    chord_timeout_ms: Option<u32>,
) {
    let bound_action_by_key_sequence = key_bindings
        .iter()
        .map(|(key_sequence, action_name)| {
            (key_sequence.clone(), build_core_bound_action(action_name))
        })
        .collect();
    let mut mode_bindings_by_name = BTreeMap::new();
    mode_bindings_by_name.insert(
        ModeName::from_text("normal"),
        ModeBindings {
            bound_action_by_key_sequence,
            removed_key_sequences: BTreeSet::new(),
        },
    );
    client.apply_config_reading(crate::tests::build_viewer_config_reading(
        None,
        None,
        Some(PartialKeybindingsConfig {
            mode_bindings_by_name: Some(mode_bindings_by_name),
            chord_timeout_ms,
            ..PartialKeybindingsConfig::default()
        }),
    ));
}

/// The schedule of a link that dropped one redial wait ago: its first dial is
/// due now.
fn build_due_redial_schedule() -> RedialSchedule {
    RedialSchedule::from_link_drop_at(compute_instant_before_now(FIRST_REDIAL_WAIT_DURATION))
}

/// The address a test link leaves from.
const TEST_LOCAL_ADDRESS: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 40000);

/// The schedule of a link whose first dial runs.
fn build_running_redial_schedule() -> RedialSchedule {
    let mut redial_schedule = build_due_redial_schedule();
    assert!(redial_schedule.start_due_dial(Instant::now()));
    redial_schedule
}

#[test]
fn the_redial_countdown_reads_whole_seconds_rounded_up_from_the_next_dial() {
    let link_dropped_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(link_dropped_at);

    assert_eq!(
        redial_schedule.build_reconnecting(link_dropped_at),
        Reconnecting {
            attempt: 1,
            retry_in_seconds: Some(1),
        }
    );
    assert_eq!(
        redial_schedule.compute_next_wakeup(link_dropped_at),
        Some(Duration::from_secs(1))
    );
    let before_first_dial = link_dropped_at + Duration::from_millis(300);
    assert_eq!(
        redial_schedule.build_reconnecting(before_first_dial),
        Reconnecting {
            attempt: 1,
            retry_in_seconds: Some(1),
        }
    );
    assert_eq!(
        redial_schedule.compute_next_wakeup(before_first_dial),
        Some(Duration::from_millis(700))
    );
    assert!(!redial_schedule.start_due_dial(before_first_dial));

    let first_dial_at = link_dropped_at + FIRST_REDIAL_WAIT_DURATION;
    assert!(redial_schedule.start_due_dial(first_dial_at));
    assert_eq!(
        redial_schedule.build_reconnecting(first_dial_at),
        Reconnecting {
            attempt: 1,
            retry_in_seconds: None,
        }
    );
    assert_eq!(redial_schedule.compute_next_wakeup(first_dial_at), None);
    assert!(
        !redial_schedule.start_due_dial(first_dial_at + Duration::from_secs(5)),
        "a running dial is never started again"
    );

    let first_dial_failed_at = link_dropped_at + Duration::from_millis(1500);
    redial_schedule.schedule_next_dial(first_dial_failed_at);
    assert_eq!(
        redial_schedule.build_reconnecting(first_dial_failed_at),
        Reconnecting {
            attempt: 2,
            retry_in_seconds: Some(2),
        }
    );
    assert_eq!(
        redial_schedule.compute_next_wakeup(first_dial_failed_at),
        Some(Duration::from_secs(1))
    );
    let during_second_pause = first_dial_failed_at + Duration::from_millis(1300);
    assert_eq!(
        redial_schedule.build_reconnecting(during_second_pause),
        Reconnecting {
            attempt: 2,
            retry_in_seconds: Some(1),
        }
    );
    assert_eq!(
        redial_schedule.compute_next_wakeup(during_second_pause),
        Some(Duration::from_millis(700))
    );
}

#[test]
fn redials_go_out_on_the_widening_schedule_without_an_end() {
    let link_dropped_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(link_dropped_at);
    let mut dial_offset_seconds = Vec::new();

    for _ in 0..9 {
        let next_dial_at = redial_schedule
            .next_dial_at
            .expect("a waiting schedule names its next dial");
        assert!(redial_schedule.start_due_dial(next_dial_at));
        dial_offset_seconds.push((next_dial_at - link_dropped_at).as_secs());
        redial_schedule.schedule_next_dial(next_dial_at);
    }

    assert_eq!(
        dial_offset_seconds,
        vec![1, 3, 7, 15, 31, 63, 123, 183, 243]
    );
    assert_eq!(redial_schedule.attempt, 10);
}

#[test]
fn an_unattended_schedule_waits_at_most_its_maximum() {
    let link_dropped_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(link_dropped_at)
        .with_maximum_retry_wait(MAX_UNATTENDED_REDIAL_WAIT_DURATION);
    let mut wait_seconds = Vec::new();

    for _ in 0..5 {
        let dial_at = redial_schedule.next_dial_at.expect("the dial is scheduled");
        assert!(redial_schedule.start_due_dial(dial_at));
        redial_schedule.schedule_next_dial(dial_at);
        let next_dial_at = redial_schedule.next_dial_at.expect("the dial is scheduled");
        wait_seconds.push((next_dial_at - dial_at).as_secs());
    }

    assert_eq!(wait_seconds, vec![2, 4, 8, 8, 8]);
}

#[test]
fn a_changed_network_dials_at_once_and_starts_the_pauses_again() {
    let link_dropped_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(link_dropped_at);
    assert!(redial_schedule.start_due_dial(link_dropped_at + Duration::from_secs(1)));
    redial_schedule.retry_wait = Duration::from_secs(32);
    redial_schedule.schedule_next_dial(link_dropped_at + Duration::from_secs(2));
    let network_changed_at = link_dropped_at + Duration::from_secs(10);

    redial_schedule.dial_at_once(network_changed_at);

    assert_eq!(redial_schedule.next_dial_at, Some(network_changed_at));
    assert_eq!(redial_schedule.attempt, 2);
    assert!(redial_schedule.start_due_dial(network_changed_at));
    redial_schedule.schedule_next_dial(network_changed_at);
    assert_eq!(
        redial_schedule.next_dial_at,
        Some(network_changed_at + Duration::from_secs(2))
    );
}

#[test]
fn an_address_that_flaps_starts_one_dial_each_second() {
    let link_dropped_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(link_dropped_at);
    redial_schedule.dial_at_once(link_dropped_at);
    assert!(redial_schedule.start_due_dial(link_dropped_at));

    // Ten changes in one second, while the first dial runs.
    let mut started_dial_count = 0;
    for change_index in 0..10 {
        let changed_at = link_dropped_at + Duration::from_millis(100 * change_index);
        redial_schedule.dial_at_once(changed_at);
        started_dial_count += u32::from(redial_schedule.start_due_dial(changed_at));
    }

    assert_eq!(started_dial_count, 0);
    assert_eq!(redial_schedule.attempt, 2);
    assert_eq!(
        redial_schedule.next_dial_at,
        Some(link_dropped_at + Duration::from_secs(1))
    );
}

#[test]
fn a_key_press_dials_at_once_and_starts_no_dial_while_one_runs() {
    let link_dropped_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(link_dropped_at);
    let first_key_at = link_dropped_at + Duration::from_millis(200);

    redial_schedule.dial_for_key_press(first_key_at);
    assert_eq!(redial_schedule.next_dial_at, Some(first_key_at));
    assert!(redial_schedule.start_due_dial(first_key_at));

    redial_schedule.dial_for_key_press(first_key_at + Duration::from_millis(50));
    assert_eq!(redial_schedule.next_dial_at, None);
    assert_eq!(redial_schedule.attempt, 1);
}

#[test]
fn a_restart_hold_takes_inputs_up_to_its_count_and_paste_caps() {
    let mut input_hold = InputHold::default();
    for _ in 0..MAX_HELD_INPUT_COUNT {
        assert_eq!(
            input_hold.hold_input(HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'a'
                ))],
                painted_input_pane_moved_by_others_count: 0
            }),
            Ok(())
        );
    }
    let refused_key_input = HeldInput::Keyboard {
        key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
            'b',
        ))],
        painted_input_pane_moved_by_others_count: 0,
    };
    assert_eq!(
        input_hold.hold_input(refused_key_input.clone()),
        Err(refused_key_input)
    );
    assert_eq!(input_hold.held_inputs.len(), MAX_HELD_INPUT_COUNT);

    let mut paste_hold = InputHold::default();
    let frame_of_text = "x".repeat(MAX_FRAME_BYTE_COUNT as usize);
    assert_eq!(
        paste_hold.hold_input(HeldInput::Paste {
            pasted_text: frame_of_text.clone(),
            painted_input_pane_moved_by_others_count: 0
        }),
        Ok(())
    );
    let refused_paste = HeldInput::Paste {
        pasted_text: String::from("y"),
        painted_input_pane_moved_by_others_count: 0,
    };
    assert_eq!(
        paste_hold.hold_input(refused_paste.clone()),
        Err(refused_paste)
    );
    assert_eq!(
        paste_hold.held_inputs,
        vec![HeldInput::Paste {
            pasted_text: frame_of_text,
            painted_input_pane_moved_by_others_count: 0
        }]
    );
    assert_eq!(
        paste_hold.held_paste_byte_count,
        MAX_FRAME_BYTE_COUNT as usize
    );
}

#[test]
fn an_overflowing_restart_hold_drops_everything_typed_during_that_restart() {
    let mut client = build_test_client();
    let mut uplink = build_test_uplink_without_link(mpsc::channel().0);
    for _ in 0..=MAX_HELD_INPUT_COUNT {
        uplink.hold_offline_input(
            &mut client,
            HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'a',
                ))],
                painted_input_pane_moved_by_others_count: 0,
            },
        );
    }
    uplink.hold_offline_input(
        &mut client,
        HeldInput::Paste {
            pasted_text: String::from("after"),
            painted_input_pane_moved_by_others_count: 0,
        },
    );

    assert_eq!(
        uplink
            .offline_hold
            .map(|offline_hold| offline_hold.held_inputs),
        None
    );
}

#[test]
fn a_restart_during_pane_placement_holds_nothing() {
    let mut client = build_test_client();
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id: PaneId::new(),
        source_tab_id: Some(TabId::new()),
        destination_tab_id: TabId::new(),
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    let mut uplink = build_test_uplink_without_link(mpsc::channel().0);
    uplink.hold_offline_input(
        &mut client,
        HeldInput::Paste {
            pasted_text: String::from("typed"),
            painted_input_pane_moved_by_others_count: 0,
        },
    );
    assert_eq!(
        uplink
            .offline_hold
            .map(|offline_hold| offline_hold.held_inputs),
        Some(Vec::new())
    );
}

/// One entry per viewer-local mode a client can be in with no frame: the move
/// chooser, and floating pane move mode of a floating pane that no frame
/// names. Each entry turns that mode on in the client it is given.
fn list_local_mode_entries() -> [fn(&mut Client); 2] {
    [
        |client| client.pane_move_mode = Some(PaneMoveMode::Choice),
        |client| {
            client.pane_move_mode =
                Some(PaneMoveMode::FloatingPaneMove(FloatingPaneMoveSelection {
                    selected_floating_pane_id: FloatingPaneId::new(),
                    draft_top_left_cell: None,
                    pending_move_command_id: None,
                }));
        },
    ]
}

#[test]
fn a_restart_during_a_local_mode_holds_nothing() {
    for enter_local_mode in list_local_mode_entries() {
        let mut client = build_test_client();
        enter_local_mode(&mut client);
        let mut uplink = build_test_uplink_without_link(mpsc::channel().0);

        uplink.hold_offline_input(
            &mut client,
            HeldInput::Paste {
                pasted_text: String::from("typed"),
                painted_input_pane_moved_by_others_count: 0,
            },
        );

        assert_eq!(
            uplink
                .offline_hold
                .map(|offline_hold| offline_hold.held_inputs),
            Some(Vec::new())
        );
    }
}

/// Send `client` a `t` release and the paste `typed`, and assert that neither
/// reaches the session: the first request read back is the `Discovery`
/// sentinel sent after both.
fn assert_key_release_and_paste_stay_in_the_viewer(mut client: Client) {
    let client_id = client.get_client_id();
    let mut control_socket = build_test_control_socket();

    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: build_key_release_for_chord(build_plain_chord('t')),
        },
        Instant::now(),
    );
    process_runtime_input(
        &mut client,
        &mut control_socket.uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("typed"),
        },
        Instant::now(),
    );

    // The sentinel goes out behind the release and the paste. A release or a
    // paste that was sent reads back ahead of it.
    control_socket
        .uplink
        .send_request(IpcRequestKind::Discovery);
    let request: IpcRequest = control_socket
        .session_connection
        .recv()
        .expect("read the first request");
    assert_eq!(
        request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Discovery,
        }
    );
}

#[test]
fn the_local_modes_keep_key_releases_and_pastes_from_the_pane() {
    for enter_local_mode in list_local_mode_entries() {
        let mut client = build_test_client();
        enter_local_mode(&mut client);
        assert_key_release_and_paste_stay_in_the_viewer(client);
    }
}

#[test]
fn losing_the_outer_terminals_focus_ends_a_local_mode() {
    for enter_local_mode in list_local_mode_entries() {
        let mut client = build_test_client();
        let client_id = client.get_client_id();
        enter_local_mode(&mut client);
        let mut screen = build_test_screen();
        let (request_sender, _request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        for runtime_event in [
            RuntimeEvent::OuterTerminalFocusChanged {
                client_id,
                is_terminal_focused: false,
            },
            RuntimeEvent::Quit,
        ] {
            incoming_sender
                .send(build_input_incoming(runtime_event, Instant::now()))
                .expect("the attachment loop accepts the input");
        }
        let mut terminal_mode_bytes: &mut [u8] = &mut [];

        let attachment_ending = run_attachment(
            &build_local_home(),
            SessionId::new(),
            client_id,
            ConnectionToken::generate(),
            None,
            &mut client,
            &mut screen,
            &mut uplink,
            TEXT_ONLY_ATTACH_SETTINGS,
            &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
            &mut terminal_mode_bytes,
            incoming_sender,
            incoming_receiver,
            None,
        );

        assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
        assert_eq!(client.pane_move_mode, None);
    }
}

#[test]
fn losing_the_outer_terminals_focus_while_redialing_ends_a_local_mode() {
    for enter_local_mode in list_local_mode_entries() {
        let mut viewer = TestViewerWithoutLink::new();
        enter_local_mode(&mut viewer.client);
        let client_id = viewer.client.get_client_id();
        viewer.queue_incoming_event(build_input_incoming(
            RuntimeEvent::OuterTerminalFocusChanged {
                client_id,
                is_terminal_focused: false,
            },
            Instant::now(),
        ));
        viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
        let (attempt_rejoin, _attempt_count) = build_counted_attempt();

        let stretch_result = viewer.run_without_link(
            LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
            Vec::new(),
            attempt_rejoin,
        );

        assert_eq!(
            stretch_result.err(),
            Some(AttachmentEnding::LeftWhileReconnecting)
        );
        assert_eq!(viewer.client.pane_move_mode, None);
    }
}

#[test]
fn quitting_while_a_redial_waits_leaves_before_any_dial() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
    let (attempt_rejoin, attempt_count) = build_counted_attempt();
    let link_dropped_at = Instant::now();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(link_dropped_at)),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert!(link_dropped_at.elapsed() < FIRST_REDIAL_WAIT_DURATION);
    assert_eq!(attempt_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        find_drawn_reconnecting_tag(&viewer.screen).as_deref(),
        Some("RECONNECTING (attempt 1, retry in 1s)")
    );
    assert_eq!(viewer.client.link_status, LinkStatus::Linked);
}

#[test]
fn quitting_while_a_dial_runs_leaves_at_once_and_the_tag_reads_dialing() {
    let mut viewer = TestViewerWithoutLink::new();
    let (attempt_rejoin, attempt_start_receiver, attempt_release_sender) = build_blocked_attempt();
    let quit_event = viewer.build_key_press_event(build_quit_chord());
    let quit_sender = viewer.incoming_sender.clone();
    let quit_thread = thread::spawn(move || {
        attempt_start_receiver.recv().expect("the due dial starts");
        quit_sender
            .send(quit_event)
            .expect("the loop's channel takes it");
    });

    let stretch_started_at = Instant::now();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(build_due_redial_schedule()),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert!(
        stretch_started_at.elapsed() < BLOCKED_ATTEMPT_WAIT_DURATION / 2,
        "the stretch left while the dial still ran"
    );
    assert_eq!(
        find_drawn_reconnecting_tag(&viewer.screen).as_deref(),
        Some("RECONNECTING (attempt 1, dialing)")
    );
    quit_thread.join().expect("the quit was sent");
    drop(attempt_release_sender);
}

#[test]
fn a_locked_viewer_leaves_with_the_quit_keybinding_while_reconnecting() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.client.set_lock_mode(LockMode::Locked);
    viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
}

#[test]
fn a_quit_left_in_the_batch_that_ended_the_link_leaves_before_any_dial() {
    let mut viewer = TestViewerWithoutLink::new();
    let leftover_quit_event = viewer.build_key_press_event(build_quit_chord());
    let (attempt_rejoin, attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        vec![leftover_quit_event],
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert_eq!(attempt_count.load(Ordering::SeqCst), 0);
}

#[test]
fn quitting_while_a_placement_waits_for_its_answer_leaves_with_the_base_keymap() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id: PaneId::new(),
        source_tab_id: Some(TabId::new()),
        destination_tab_id: TabId::new(),
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: Some(CommandId::new()),
    });
    assert!(viewer.client.is_placement_confirmation_pending());
    viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
}

#[test]
fn a_quit_bound_as_a_key_sequence_leaves_while_reconnecting() {
    let mut viewer = TestViewerWithoutLink::new();
    let pane_group_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));
    bind_quit_in_normal_mode(
        &mut viewer.client,
        KeySequence::from_first_and_rest(pane_group_chord, vec![build_plain_chord('z')]),
    );
    viewer.queue_incoming_event(viewer.build_key_press_event(pane_group_chord));
    viewer.queue_incoming_event(viewer.build_key_press_event(build_plain_chord('z')));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
}

#[test]
fn while_reconnecting_an_open_sequence_shows_its_hint_once_its_hint_deadline_passed() {
    // `<C-p>` was read one which-key delay ago. The stretch judges the open
    // sequence's deadlines at its first pass, and the frame it draws carries
    // the sequence.
    let mut viewer = TestViewerWithoutLink::new();
    let prefix_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));
    let key_read_at =
        compute_instant_before_now(viewer.client.keymap_catalog.get_which_key_delay());
    assert_eq!(
        viewer
            .client
            .resolve_key(prefix_chord, build_input_read_stamp(key_read_at)),
        KeyOutcome::Pending
    );
    assert!(viewer.client.is_continuation_hint_hidden());
    viewer.queue_incoming_event(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(stretch_result.err(), Some(AttachmentEnding::TerminalGone));
    assert!(!viewer.client.is_continuation_hint_hidden());
    assert_eq!(
        viewer
            .screen
            .shown_viewer_paint
            .as_ref()
            .map(|viewer_paint| viewer_paint.pending_key_sequence.clone()),
        Some(Some(KeySequence::from(prefix_chord)))
    );
}

#[test]
fn a_quit_on_an_ambiguous_prefix_leaves_when_its_deadline_passes_while_reconnecting() {
    let mut viewer = TestViewerWithoutLink::new();
    let pane_group_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));
    bind_quit_in_normal_mode(&mut viewer.client, KeySequence::from(pane_group_chord));
    let chord_pressed_at =
        compute_instant_before_now(viewer.client.keymap_catalog.get_chord_timeout());
    assert_eq!(
        viewer
            .client
            .resolve_key(pane_group_chord, build_input_read_stamp(chord_pressed_at)),
        KeyOutcome::Pending,
        "the quit chord opens longer pane bindings too"
    );
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
}

#[test]
fn keys_resizes_and_stale_frames_while_redialing_send_nothing_and_a_hangup_ends_the_stretch() {
    let mut viewer = TestViewerWithoutLink::new();
    let sequence_opener_chord = get_sequence_opener(&viewer.client);
    viewer.queue_incoming_event(viewer.build_key_press_event(build_plain_chord('a')));
    viewer.queue_incoming_event(viewer.build_key_press_event(sequence_opener_chord));
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::Resize {
            client_id: viewer.client.get_client_id(),
            viewport_size: Size {
                column_count: 100,
                row_count: 40,
            },
            pane_area: None,
            can_pan_panes: false,
            cell_size: None,
        },
        Instant::now(),
    ));
    viewer.queue_incoming_event(Incoming::Painted {
        connection_index: INITIAL_CONNECTION_INDEX,
        received_painted_frame: Box::new(build_received_painted_frame(build_test_painted_frame())),
    });
    viewer.queue_incoming_event(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let (attempt_rejoin, attempt_start_receiver, _attempt_release_sender) = build_blocked_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(stretch_result.err(), Some(AttachmentEnding::TerminalGone));
    assert_eq!(viewer.client.get_viewport_size(), TEST_VIEWPORT_SIZE);
    assert_eq!(
        viewer.client.get_pending_key_sequence(),
        Some(&KeySequence::from(sequence_opener_chord)),
        "the sequence opener keeps its breadcrumb"
    );
    assert_eq!(
        find_drawn_reconnecting_tag(&viewer.screen).as_deref(),
        Some("RECONNECTING (attempt 1, dialing)"),
        "the first key dials at once"
    );
    assert_eq!(
        attempt_start_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(())
    );
    assert_eq!(
        attempt_start_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty),
        "both keys start one dial"
    );
    assert_eq!(
        viewer.incoming_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty),
        "every queued event was taken off the channel"
    );
}

#[test]
fn a_redial_that_joins_hands_back_the_session_and_holds_the_typed_input() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    viewer.queue_incoming_event(viewer.build_key_press_event(build_plain_chord('a')));
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("pasted"),
        },
        Instant::now(),
    ));
    let (joined_answer, mut session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    let Ok((joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(
        held_inputs,
        vec![
            HeldInput::Keyboard {
                key_inputs: build_key_inputs_for_text("a"),
                painted_input_pane_moved_by_others_count: 0,
            },
            HeldInput::Paste {
                pasted_text: String::from("pasted"),
                painted_input_pane_moved_by_others_count: 0,
            },
        ]
    );
    assert_eq!(viewer.client.link_status, LinkStatus::Linked);
    assert_eq!(
        find_drawn_reconnecting_tag(&viewer.screen),
        None,
        "the join draws the screen once more without the reconnecting tag"
    );
    assert!(
        find_drawn_tabline_text(&viewer.screen).contains(" RECONNECTED "),
        "the join draws the reconnected tag"
    );
    assert!(viewer
        .client
        .compute_next_reconnected_tag_wakeup(Instant::now())
        .is_some_and(|wakeup_duration| wakeup_duration <= crate::RECONNECTED_TAG_DURATION));
    // The loop took the join: closing it sends no `Leaving`.
    drop(joined_session);
    let Err(IpcError::Disconnected) = session_connection.recv::<IpcRequest>() else {
        panic!("a join the loop took closes with no request on it");
    };
}

#[test]
fn many_keys_while_a_redial_waits_start_one_dial_at_once() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    let mut waiting_schedule = RedialSchedule::from_link_drop_at(Instant::now());
    waiting_schedule.next_dial_at = Some(Instant::now() + Duration::from_secs(60));
    let typed_keys = (0..20)
        .map(|_| viewer.build_key_press_event(build_plain_chord('a')))
        .collect();
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counted_attempts = Arc::clone(&attempt_count);
    let attempt_rejoin: AttemptRejoin = Arc::new(move |_: &AtomicBool| {
        counted_attempts.fetch_add(1, Ordering::SeqCst);
        // The dial runs while the other keys are read.
        thread::sleep(Duration::from_millis(1200));
        let (joined_session, session_connection) = build_joined_session(client_id);
        std::mem::forget(session_connection);
        RejoinAnswer::Joined(Box::new(JoinedSessionGuard::from_joined_session(
            joined_session,
        )))
    });
    let started_at = Instant::now();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(waiting_schedule),
        typed_keys,
        attempt_rejoin,
    );

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the dial joins");
    };
    assert_eq!(held_inputs.len(), 20);
    assert_eq!(attempt_count.load(Ordering::SeqCst), 1);
    assert!(started_at.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_changed_network_overtakes_a_dial_that_hangs() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    let change_sender = viewer.incoming_sender.clone();
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counted_attempts = Arc::clone(&attempt_count);
    let attempt_rejoin: AttemptRejoin = Arc::new(move |is_superseded: &AtomicBool| {
        if counted_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            // The first dial hangs in the network that is gone. The answer it
            // gives once a newer dial took its place ends nothing.
            change_sender
                .send(Incoming::NetworkChanged)
                .expect("the loop's channel takes it");
            while !is_superseded.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            return RejoinAnswer::Ended(AttachmentEnding::TerminalGone);
        }
        thread::sleep(Duration::from_millis(200));
        let (joined_session, session_connection) = build_joined_session(client_id);
        std::mem::forget(session_connection);
        RejoinAnswer::Joined(Box::new(JoinedSessionGuard::from_joined_session(
            joined_session,
        )))
    });

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(build_due_redial_schedule()),
        Vec::new(),
        attempt_rejoin,
    );

    let Ok((joined_session, _held_inputs)) = stretch_result else {
        panic!("the second dial joins");
    };
    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(attempt_count.load(Ordering::SeqCst), 2);
}

#[test]
fn a_restarted_session_out_of_reach_is_dialled_again_and_does_not_end_the_terminal() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    viewer.attempt_redial = Some(Arc::new(move |_: &AtomicBool| {
        let (joined_session, session_connection) = build_joined_session(client_id);
        std::mem::forget(session_connection);
        RejoinAnswer::Joined(Box::new(JoinedSessionGuard::from_joined_session(
            joined_session,
        )))
    }));
    let attempt_rejoin: AttemptRejoin =
        Arc::new(|_: &AtomicBool| RejoinAnswer::Ended(AttachmentEnding::Restarting));

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((joined_session, _held_inputs)) = stretch_result else {
        panic!("the redial joins");
    };
    assert_eq!(joined_session.attach_answer.client_id, client_id);
}

#[test]
fn an_unreachable_redial_schedules_the_next_dial_with_a_wider_pause() {
    let mut viewer = TestViewerWithoutLink::new();
    let running_dial_schedule = build_running_redial_schedule();
    let leftover_events = vec![
        build_attempt_end(RejoinAnswer::Unreachable(CliError::IpcUnavailable {
            detail: String::from("connection refused"),
        })),
        viewer.build_key_press_event(build_quit_chord()),
    ];
    let (attempt_rejoin, attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(running_dial_schedule),
        leftover_events,
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert_eq!(
        find_drawn_reconnecting_tag(&viewer.screen).as_deref(),
        Some("RECONNECTING (attempt 2, retry in 2s)")
    );
    assert_eq!(attempt_count.load(Ordering::SeqCst), 0);
}

#[test]
fn a_redial_that_reaches_another_machine_says_so_once_and_dials_again() {
    let mut viewer = TestViewerWithoutLink::new();
    let build_other_certificate_end = || {
        build_attempt_end(build_redial_answer(
            Err(DialError::Refused(CliError::ServerCertificateMismatch {
                detail: String::from("192.0.2.7:7654 presented another certificate"),
            })),
            ClientId::new(),
            None,
        ))
    };
    let mut running_dial_schedule = build_running_redial_schedule();
    running_dial_schedule.maximum_retry_wait = Duration::ZERO;
    viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(running_dial_schedule),
        vec![build_other_certificate_end(), build_other_certificate_end()],
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    let notices: Vec<(&str, u32)> = viewer
        .client
        .get_notification_history()
        .list_merged_entries()
        .map(|notice| (notice.text.as_str(), notice.repeat_count))
        .collect();
    assert_eq!(
        notices,
        [(
            "192.0.2.7:7654 presented another certificate. koshi dials again until you quit",
            1
        )]
    );
}

#[test]
fn a_refused_redial_ends_the_stretch_at_once_with_that_refusal() {
    let mut viewer = TestViewerWithoutLink::new();
    let attempt_rejoin: AttemptRejoin = Arc::new(|_: &AtomicBool| {
        build_redial_answer(
            Err(DialError::Refused(CliError::Runtime {
                detail: String::from("the server host:7654 did not admit the connection"),
            })),
            ClientId::new(),
            None,
        )
    });

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(build_due_redial_schedule()),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LinkLost(Box::new(CliError::Runtime {
            detail: String::from("the server host:7654 did not admit the connection"),
        })))
    );
}

#[test]
fn keys_and_pastes_during_a_restart_are_held_in_order_for_the_restarted_session() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    viewer.queue_incoming_event(viewer.build_key_press_event(build_plain_chord('a')));
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("pasted"),
        },
        Instant::now(),
    ));
    viewer.queue_incoming_event(viewer.build_key_press_event(build_plain_chord('b')));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(
        held_inputs,
        vec![
            HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'a'
                ))],
                painted_input_pane_moved_by_others_count: 0
            },
            HeldInput::Paste {
                pasted_text: String::from("pasted"),
                painted_input_pane_moved_by_others_count: 0
            },
            HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'b'
                ))],
                painted_input_pane_moved_by_others_count: 0
            },
        ]
    );
}

/// A key read against move count `2`, a binding fired against `3` and a paste
/// read against `4` are held, and the newest painted frame carries `7`: they go
/// up in order, tagged `2`, `3` and `4`.
#[test]
fn held_inputs_go_up_in_the_order_they_were_typed_each_with_the_tag_of_its_read() {
    let mut client = build_test_client();
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 7,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    send_after_rejoin(
        &mut client,
        &mut uplink,
        vec![
            HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'a',
                ))],
                painted_input_pane_moved_by_others_count: 2,
            },
            HeldInput::FiredBinding {
                dispatch_plan: DispatchPlan::Command(Box::new(Command::NewTab(
                    NewTabArgs::default(),
                ))),
                fired_action: FiredAction {
                    action_reference: build_test_action_reference("new-tab"),
                    painted_input_pane_moved_by_others_count: 3,
                },
            },
            HeldInput::Paste {
                pasted_text: String::from("pasted"),
                painted_input_pane_moved_by_others_count: 4,
            },
        ],
    );

    let sent_requests: Vec<IpcRequest> = request_receiver.try_iter().collect();
    assert_eq!(sent_requests.len(), 3);
    assert_eq!(
        sent_requests[0].request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 2,
        }
    );
    let IpcRequestKind::SubmitCommand {
        command_envelope,
        fired_action,
    } = &sent_requests[1].request_kind
    else {
        panic!("the held binding goes up as its command");
    };
    assert_eq!(
        command_envelope.command,
        Command::NewTab(NewTabArgs::default())
    );
    assert_eq!(
        *fired_action,
        Some(FiredAction {
            action_reference: build_test_action_reference("new-tab"),
            painted_input_pane_moved_by_others_count: 3,
        })
    );
    assert_eq!(
        sent_requests[2].request_kind,
        IpcRequestKind::Paste {
            pasted_text: String::from("pasted"),
            painted_input_pane_moved_by_others_count: 4,
            input_sequence: None,
        }
    );
}

#[test]
fn an_overflowing_restart_hold_still_leaves_on_the_quit_keybinding() {
    let mut viewer = TestViewerWithoutLink::new();
    let mut leftover_events: Vec<Incoming> = (0..=MAX_HELD_INPUT_COUNT)
        .map(|_| viewer.build_key_press_event(build_plain_chord('a')))
        .collect();
    leftover_events.push(viewer.build_key_press_event(build_quit_chord()));
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, leftover_events, attempt_rejoin);

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
}

#[test]
fn a_restart_whose_hold_overflowed_joins_with_nothing_held() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    let leftover_events: Vec<Incoming> = (0..=MAX_HELD_INPUT_COUNT)
        .map(|_| viewer.build_key_press_event(build_plain_chord('a')))
        .collect();
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, leftover_events, attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(held_inputs, Vec::new());
}

#[test]
fn keys_typed_after_the_lock_key_resolve_in_locked_mode_before_the_session_answers() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    for key_chord in [build_lock_chord(), build_tab_chord()] {
        process_runtime_input(
            &mut client,
            &mut uplink,
            RuntimeEvent::KeyInput {
                client_id,
                key_input: crate::tests::build_key_input_for_chord(key_chord),
            },
            Instant::now(),
        );
    }

    let sent_request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .collect();
    let [IpcRequestKind::SubmitCommand {
        command_envelope: lock_command_envelope,
        ..
    }, tab_request_kind] = sent_request_kinds.as_slice()
    else {
        panic!("the lock key and Tab send two requests, not {sent_request_kinds:?}");
    };
    assert_eq!(
        lock_command_envelope.command,
        build_expected_lock_command(true)
    );
    assert_eq!(
        lock_command_envelope.command_source,
        CommandSource::from_key_binding(client_id)
    );
    assert_eq!(
        *tab_request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_tab_chord())],
            painted_input_pane_moved_by_others_count: 0,
        }
    );
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    assert_eq!(
        client.get_pending_lock_command_id(),
        Some(lock_command_envelope.command_id)
    );
}

#[test]
fn a_quit_key_bound_in_normal_mode_alone_reaches_the_pane_right_after_the_lock_key() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let quit_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('x'));
    bind_quit_in_normal_mode(&mut client, KeySequence::from(quit_chord));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    for key_chord in [build_lock_chord(), quit_chord] {
        process_runtime_input(
            &mut client,
            &mut uplink,
            RuntimeEvent::KeyInput {
                client_id,
                key_input: crate::tests::build_key_input_for_chord(key_chord),
            },
            Instant::now(),
        );
    }

    let sent_request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .collect();
    let [IpcRequestKind::SubmitCommand {
        command_envelope: lock_command_envelope,
        ..
    }, quit_key_request_kind] = sent_request_kinds.as_slice()
    else {
        panic!("the lock key and <C-x> send two requests, not {sent_request_kinds:?}");
    };
    assert_eq!(
        lock_command_envelope.command,
        build_expected_lock_command(true)
    );
    assert_eq!(
        *quit_key_request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(quit_chord)],
            painted_input_pane_moved_by_others_count: 0,
        }
    );
}

#[test]
fn a_toggle_lock_binding_goes_up_as_the_lock_mode_it_sets() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let toggle_lock_binding = build_core_fired_action("toggle-lock");

    assert_eq!(
        uplink.submit_bound_action(&mut client, toggle_lock_binding.clone(), None),
        ControlFlow::Continue(())
    );
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    assert_eq!(
        uplink.submit_bound_action(&mut client, toggle_lock_binding, None),
        ControlFlow::Continue(())
    );

    let sent_commands: Vec<(CommandId, Command)> = request_receiver
        .try_iter()
        .map(|sent_request| match sent_request.request_kind {
            IpcRequestKind::SubmitCommand {
                command_envelope, ..
            } => (command_envelope.command_id, command_envelope.command),
            other_request_kind => panic!("a toggle sends a command, not {other_request_kind:?}"),
        })
        .collect();
    assert_eq!(
        sent_commands
            .iter()
            .map(|(_, command)| command.clone())
            .collect::<Vec<Command>>(),
        vec![
            build_expected_lock_command(true),
            build_expected_lock_command(false)
        ]
    );
    assert_ne!(sent_commands[0].0, sent_commands[1].0);
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(
        client.get_pending_lock_command_id(),
        Some(sent_commands[1].0)
    );
}

#[test]
fn the_minimize_all_binding_sends_the_session_toggle_and_keeps_the_tray_open() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true, false]);
    let mut client = build_client_with_open_tray(&mouse_frame);
    let open_floating_pane_tray = client.floating_pane_tray;
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.submit_bound_action(
            &mut client,
            build_core_fired_action("toggle-minimize-all-floating-panes"),
            Some(&mouse_frame),
        ),
        ControlFlow::Continue(())
    );

    let sent_commands: Vec<Command> = request_receiver
        .try_iter()
        .map(|sent_request| match sent_request.request_kind {
            IpcRequestKind::SubmitCommand {
                command_envelope, ..
            } => command_envelope.command,
            other_request_kind => panic!("the binding sends a command, not {other_request_kind:?}"),
        })
        .collect();
    assert_eq!(sent_commands, [Command::ToggleAllFloatingPanesMinimized]);
    assert_eq!(client.floating_pane_tray, open_floating_pane_tray);
}

#[test]
fn two_presses_on_the_painted_tray_button_in_one_read_open_the_tray_and_close_it() {
    let (mut mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[false]);
    mouse_frame.client_snapshot.is_mouse_selection_enabled = true;
    // The painted tabline ends in ` SELECT ` and shows the tray button at
    // (69, 0) to (71, 0). The open tray's tabline ends in ` TRAY · SELECT `
    // and puts the button at (62, 0) to (64, 0).
    let button_cell = Point { column: 70, row: 0 };
    for (press_count, expected_floating_pane_tray) in [
        (
            1,
            Some(FloatingPaneTray {
                selected_tile_index: 0,
                hovered_tile_index: None,
            }),
        ),
        (2, None),
    ] {
        let mut client = build_client_viewing(&mouse_frame);
        let client_id = client.get_client_id();
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let mut cell_size_query =
            terminal::CellSizeQuery::from_current_measurement(None, false, false);
        let mut pending_mouse_actions = Vec::new();

        assert_eq!(
            handle_terminal_input_event(
                &mut client,
                &mut uplink,
                &mut cell_size_query,
                Some(&mouse_frame),
                None,
                TerminalInput {
                    runtime_events: (0..press_count)
                        .map(|_| RuntimeEvent::MouseInput {
                            client_id,
                            mouse_input: build_mouse_press(button_cell),
                        })
                        .collect(),
                    read_stamp: build_input_read_stamp(Instant::now()),
                },
                &mut Vec::new(),
                &mut pending_mouse_actions,
            ),
            ControlFlow::Continue(())
        );

        assert_eq!(
            client.floating_pane_tray, expected_floating_pane_tray,
            "{press_count} presses"
        );
        assert_eq!(pending_mouse_actions, Vec::new());
        assert_eq!(
            request_receiver.try_recv().err(),
            Some(mpsc::TryRecvError::Empty)
        );
    }
}

#[test]
fn lock_keys_during_a_restart_switch_the_mode_the_next_key_resolves_in() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    for key_chord in [
        build_lock_chord(),
        build_tab_chord(),
        build_lock_chord(),
        build_tab_chord(),
    ] {
        viewer.queue_incoming_event(viewer.build_key_press_event(key_chord));
    }
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    let [HeldInput::LockCommand {
        lock_command_id: first_lock_command_id,
        lock_mode: LockMode::Locked,
        fired_action: lock_fired_action,
        lock_state_before_command: (LockMode::Normal, None),
    }, HeldInput::Keyboard {
        key_inputs: locked_tab_key_inputs,
        painted_input_pane_moved_by_others_count: 0,
    }, HeldInput::LockCommand {
        lock_command_id: second_lock_command_id,
        lock_mode: LockMode::Normal,
        fired_action: unlock_fired_action,
        lock_state_before_command: unlock_state_before_command,
    }, HeldInput::FiredBinding {
        dispatch_plan: next_tab_plan,
        fired_action: next_tab_fired_action,
    }] = held_inputs.as_slice()
    else {
        panic!("lock, Tab, unlock and Tab are held as they resolved, not {held_inputs:?}");
    };
    assert_eq!(*lock_fired_action, build_core_fired_action("lock"));
    assert_eq!(*unlock_fired_action, build_core_fired_action("unlock"));
    assert_eq!(*next_tab_fired_action, build_core_fired_action("next-tab"));
    assert_ne!(first_lock_command_id, second_lock_command_id);
    assert_eq!(
        *unlock_state_before_command,
        (LockMode::Locked, Some(*first_lock_command_id))
    );
    assert_eq!(
        *locked_tab_key_inputs,
        vec![crate::tests::build_key_input_for_chord(build_tab_chord())]
    );
    assert_eq!(
        *next_tab_plan,
        DispatchPlan::Command(Box::new(Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Next,
            client_id: None,
        })))
    );
    assert_eq!(viewer.client.get_lock_mode(), LockMode::Normal);
    assert_eq!(
        viewer.client.get_pending_lock_command_id(),
        Some(*second_lock_command_id)
    );
}

#[test]
fn a_lock_key_during_a_redial_is_held_and_switches_the_mode() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    viewer.queue_incoming_event(viewer.build_key_press_event(build_lock_chord()));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    let [HeldInput::LockCommand {
        lock_command_id,
        lock_mode: LockMode::Locked,
        lock_state_before_command: (LockMode::Normal, None),
        ..
    }] = held_inputs.as_slice()
    else {
        panic!("the lock key is held as its lock command, not {held_inputs:?}");
    };
    assert_eq!(viewer.client.get_lock_mode(), LockMode::Locked);
    assert_eq!(
        viewer.client.get_pending_lock_command_id(),
        Some(*lock_command_id)
    );
}

#[test]
fn keybinding_hint_popup_bindings_with_no_link_run_on_the_viewer_and_are_held_as_nothing() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink_without_link(request_sender);

    for action_name in [
        "toggle-keybinding-hint-popup",
        "scroll-keybinding-hint-popup-down",
    ] {
        assert_eq!(
            hold_fired_binding(
                &mut client,
                &mut uplink,
                build_core_fired_action(action_name)
            ),
            ControlFlow::Continue(())
        );
    }
    assert_eq!(
        client
            .find_shown_keybinding_hint_popup()
            .map(|shown_keybinding_hint_popup| shown_keybinding_hint_popup.first_shown_row_index),
        Some(1),
        "the toggle opens the popup and the step scrolls it"
    );
    assert_eq!(
        hold_fired_binding(
            &mut client,
            &mut uplink,
            build_core_fired_action("close-keybinding-hint-popup"),
        ),
        ControlFlow::Continue(())
    );
    assert_eq!(client.get_keybinding_hint_popup_content(), None);
    assert_eq!(
        uplink
            .offline_hold
            .map(|offline_hold| offline_hold.held_inputs),
        Some(Vec::new())
    );
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_restart_drops_a_text_only_key_that_closes_the_keybinding_hint_popup() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    viewer.client.open_keybinding_hint_popup(false);
    assert!(viewer.client.get_keybinding_hint_popup_content().is_some());
    viewer.queue_incoming_event(Incoming::Input(Box::new(TerminalInput {
        runtime_events: vec![
            RuntimeEvent::KeyInput {
                client_id,
                key_input: build_text_only_key_input(KeyEventKind::Press),
            },
            build_key_press_runtime_event(&viewer.client, build_plain_chord('b')),
        ],
        read_stamp: build_input_read_stamp(Instant::now()),
    })));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(viewer.client.get_keybinding_hint_popup_content(), None);
    assert_eq!(
        held_inputs,
        vec![HeldInput::Keyboard {
            key_inputs: build_key_inputs_for_text("b"),
            painted_input_pane_moved_by_others_count: 0
        }]
    );
}

#[test]
fn a_binding_the_action_table_refuses_is_held_as_nothing() {
    let mut client = build_test_client();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink_without_link(request_sender);
    let unregistered_binding = build_core_fired_action("no-such-action");

    assert_eq!(
        hold_fired_binding(&mut client, &mut uplink, unregistered_binding),
        ControlFlow::Continue(())
    );

    assert_eq!(
        uplink
            .offline_hold
            .map(|offline_hold| offline_hold.held_inputs),
        Some(Vec::new())
    );
}

/// While a restarted session is awaited, the newest painted frame carries move
/// count `1`. A `core:toggle-lock` binding and a notification center binding,
/// both typed against move count `0`, are held as nothing, leave the lock mode
/// `Normal`, and each post `<action>: your view changed as you typed`. The
/// same `core:toggle-lock` binding typed against move count `1` is held, and
/// switches the lock mode to `Locked`.
#[test]
fn a_binding_typed_against_an_older_painted_frame_during_a_restart_is_held_as_nothing_and_warns() {
    let mut client = build_test_client();
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 1,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink_without_link(request_sender);

    let stale_lock_flow = hold_fired_binding(
        &mut client,
        &mut uplink,
        build_core_fired_action("toggle-lock"),
    );
    let stale_center_flow = hold_fired_binding(
        &mut client,
        &mut uplink,
        build_core_fired_action("toggle-notification-center"),
    );

    assert_eq!(
        (stale_lock_flow, stale_center_flow),
        (ControlFlow::Continue(()), ControlFlow::Continue(()))
    );
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(client.get_pending_lock_command_id(), None);
    assert_eq!(
        uplink
            .offline_hold
            .as_ref()
            .map(|offline_hold| offline_hold.held_inputs.as_slice()),
        Some([].as_slice())
    );
    let posted_texts: Vec<String> = client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect();
    assert_eq!(
        posted_texts,
        vec![
            String::from("core:toggle-lock: your view changed as you typed."),
            String::from("core:toggle-notification-center: your view changed as you typed."),
        ]
    );

    let current_lock_binding = FiredAction {
        painted_input_pane_moved_by_others_count: 1,
        ..build_core_fired_action("toggle-lock")
    };
    let current_lock_flow =
        hold_fired_binding(&mut client, &mut uplink, current_lock_binding.clone());

    assert_eq!(current_lock_flow, ControlFlow::Continue(()));
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    let offline_hold = uplink.offline_hold.expect("the hold is not full");
    let [HeldInput::LockCommand {
        lock_command_id,
        lock_mode: LockMode::Locked,
        fired_action,
        lock_state_before_command: (LockMode::Normal, None),
    }] = offline_hold.held_inputs.as_slice()
    else {
        panic!("the current lock binding is held as its lock command");
    };
    assert_eq!(*fired_action, current_lock_binding);
    assert_eq!(client.get_pending_lock_command_id(), Some(*lock_command_id));
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

/// The newest painted frame carries move count `1`. A `core:toggle-lock`
/// binding typed against move count `0` leaves the lock mode `Normal` with no
/// lock command pending, sends nothing, and posts
/// `core:toggle-lock: your view changed as you typed`.
#[test]
fn a_lock_binding_typed_against_an_older_painted_frame_keeps_the_lock_mode_and_warns() {
    let mut client = build_test_client();
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 1,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.submit_bound_action(&mut client, build_core_fired_action("toggle-lock"), None),
        ControlFlow::Continue(())
    );

    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(client.get_pending_lock_command_id(), None);
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    let posted_texts: Vec<String> = client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect();
    assert_eq!(
        posted_texts,
        vec![String::from(
            "core:toggle-lock: your view changed as you typed."
        )]
    );
}

#[test]
fn an_overflowing_hold_puts_back_the_lock_mode_from_before_its_first_lock_command() {
    let mut client = build_test_client();
    let lock_command_id_sent_before_the_restart = CommandId::new();
    client.apply_lock_command(lock_command_id_sent_before_the_restart, LockMode::Locked);
    let mut uplink = build_test_uplink_without_link(mpsc::channel().0);
    let held_unlock_input = build_held_binding(
        &mut client,
        DispatchPlan::Command(Box::new(build_expected_lock_command(false))),
        build_core_fired_action("unlock"),
    );
    let HeldInput::LockCommand {
        lock_command_id: held_unlock_command_id,
        ..
    } = held_unlock_input
    else {
        panic!("an unlock binding is held as a lock command, not {held_unlock_input:?}");
    };
    assert_eq!(
        held_unlock_input,
        HeldInput::LockCommand {
            lock_command_id: held_unlock_command_id,
            lock_mode: LockMode::Normal,
            fired_action: build_core_fired_action("unlock"),
            lock_state_before_command: (
                LockMode::Locked,
                Some(lock_command_id_sent_before_the_restart)
            ),
        }
    );
    uplink.hold_offline_input(&mut client, held_unlock_input);
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(
        client.get_pending_lock_command_id(),
        Some(held_unlock_command_id)
    );
    let held_lock_input = build_held_binding(
        &mut client,
        DispatchPlan::Command(Box::new(build_expected_lock_command(true))),
        build_core_fired_action("lock"),
    );
    let HeldInput::LockCommand {
        lock_command_id: held_lock_command_id,
        ..
    } = held_lock_input
    else {
        panic!("a lock binding is held as a lock command, not {held_lock_input:?}");
    };
    uplink.hold_offline_input(&mut client, held_lock_input);
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    assert_eq!(
        client.get_pending_lock_command_id(),
        Some(held_lock_command_id)
    );

    for _ in 0..MAX_HELD_INPUT_COUNT - 1 {
        uplink.hold_offline_input(
            &mut client,
            HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'a',
                ))],
                painted_input_pane_moved_by_others_count: 0,
            },
        );
    }

    assert_eq!(
        uplink
            .offline_hold
            .map(|offline_hold| offline_hold.held_inputs),
        None
    );
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    assert_eq!(
        client.get_pending_lock_command_id(),
        Some(lock_command_id_sent_before_the_restart)
    );
}

#[test]
fn a_restart_rejoin_closes_the_open_center_and_holds_the_keys_typed_after_it() {
    let mut client = build_test_client();
    client.notification_history.open_notification_center(true);
    client.set_link_status(LinkStatus::AwaitingRestartedSession);
    let mut uplink = build_test_uplink_without_link(mpsc::channel().0);
    let typed_key_input = HeldInput::Keyboard {
        key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
            'a',
        ))],
        painted_input_pane_moved_by_others_count: 0,
    };

    uplink.hold_offline_input(&mut client, typed_key_input.clone());

    assert_eq!(
        uplink
            .offline_hold
            .map(|offline_hold| offline_hold.held_inputs),
        Some(vec![typed_key_input])
    );
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn held_lock_commands_go_up_under_their_own_ids_and_leave_the_mode_and_open_sequence_alone() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    client.apply_lock_command(CommandId::new(), LockMode::Normal);
    let open_sequence_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));
    assert_eq!(
        client.resolve_key(open_sequence_chord, build_input_read_stamp(Instant::now())),
        KeyOutcome::Pending
    );
    let first_lock_command_id = CommandId::new();
    let second_lock_command_id = CommandId::new();

    send_after_rejoin(
        &mut client,
        &mut uplink,
        vec![
            HeldInput::LockCommand {
                lock_command_id: first_lock_command_id,
                lock_mode: LockMode::Locked,
                fired_action: build_core_fired_action("lock"),
                lock_state_before_command: (LockMode::Normal, None),
            },
            HeldInput::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_tab_chord())],
                painted_input_pane_moved_by_others_count: 0,
            },
            HeldInput::LockCommand {
                lock_command_id: second_lock_command_id,
                lock_mode: LockMode::Normal,
                fired_action: build_core_fired_action("unlock"),
                lock_state_before_command: (LockMode::Locked, Some(first_lock_command_id)),
            },
        ],
    );

    let sent_requests: Vec<IpcRequest> = request_receiver.try_iter().collect();
    let [first_lock_request, tab_request, second_lock_request] = sent_requests.as_slice() else {
        panic!("three held inputs send three requests, not {sent_requests:?}");
    };
    let IpcRequestKind::SubmitCommand {
        command_envelope: first_lock_envelope,
        ..
    } = &first_lock_request.request_kind
    else {
        panic!("a held lock command goes up as a command");
    };
    assert_eq!(first_lock_envelope.command_id, first_lock_command_id);
    assert_eq!(
        first_lock_envelope.command,
        build_expected_lock_command(true)
    );
    assert_eq!(
        tab_request.request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_tab_chord())],
            painted_input_pane_moved_by_others_count: 0,
        }
    );
    let IpcRequestKind::SubmitCommand {
        command_envelope: second_lock_envelope,
        ..
    } = &second_lock_request.request_kind
    else {
        panic!("a held lock command goes up as a command");
    };
    assert_eq!(second_lock_envelope.command_id, second_lock_command_id);
    assert_eq!(
        second_lock_envelope.command,
        build_expected_lock_command(false)
    );
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(
        client.get_pending_lock_command_id(),
        Some(second_lock_command_id)
    );
    assert_eq!(
        client.get_pending_key_sequence(),
        Some(&KeySequence::from(open_sequence_chord))
    );
}

#[test]
fn a_new_connection_with_no_held_lock_command_waits_for_no_lock_command() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    client.apply_lock_command(CommandId::new(), LockMode::Locked);

    send_after_rejoin(&mut client, &mut uplink, Vec::new());

    assert_eq!(request_receiver.try_iter().count(), 0);
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    assert_eq!(client.get_pending_lock_command_id(), None);
}

#[test]
fn a_join_read_before_a_quit_hands_the_quit_to_the_new_link() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((joined_session, held_inputs)) = stretch_result else {
        panic!("the join was read first");
    };
    assert_eq!(joined_session.attach_answer.client_id, client_id);
    assert_eq!(held_inputs, Vec::new());
    let Ok(Incoming::Input(terminal_input)) = viewer.incoming_receiver.try_recv() else {
        panic!("the quit stays on the channel for the linked loop");
    };
    let [RuntimeEvent::KeyInput { key_input, .. }] = terminal_input.runtime_events.as_slice()
    else {
        panic!("the quit stays a key");
    };
    assert_eq!(
        *key_input,
        crate::tests::build_key_input_for_chord(build_quit_chord())
    );
}

#[test]
fn a_quit_read_before_a_join_leaves_and_closes_the_joined_connection() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    viewer.queue_incoming_event(viewer.build_key_press_event(build_quit_chord()));
    let (joined_answer, mut session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);
    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    drop(viewer);

    assert_joined_connection_leaves_then_closes(&mut session_connection);
}

#[test]
fn a_join_whose_attempt_finds_the_channel_gone_leaves_and_closes_the_joined_connection() {
    let (joined_session, mut session_connection) = build_joined_session(ClientId::new());
    let unanswered_joined_session = Mutex::new(Some(joined_session));
    let attempt_rejoin: AttemptRejoin = Arc::new(move |_: &AtomicBool| {
        let joined_session = unanswered_joined_session
            .lock()
            .expect("the join outlives every panic")
            .take()
            .expect("the attempt runs once");
        RejoinAnswer::Joined(Box::new(JoinedSessionGuard::from_joined_session(
            joined_session,
        )))
    });
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    drop(incoming_receiver);

    spawn_rejoin_attempt(attempt_rejoin, incoming_sender);

    assert_joined_connection_leaves_then_closes(&mut session_connection);
}

#[test]
fn a_rejoin_attempt_that_panics_ends_the_stretch_as_a_lost_link() {
    let mut viewer = TestViewerWithoutLink::new();
    let attempt_rejoin: AttemptRejoin = Arc::new(|_: &AtomicBool| panic!("the attempt broke"));

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LinkLost(Box::new(CliError::Runtime {
            detail: String::from(
                "the attempt to reach the session again stopped on an internal error"
            ),
        })))
    );
}

#[test]
fn a_cell_size_reply_while_reconnecting_is_taken_by_the_query() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, true, true);
    let measured_cell_size = koshi_core::geometry::PixelCellSize::from_pixel_dimensions(10, 20)
        .expect("positive cell dimensions");
    let leftover_events = vec![
        build_input_incoming(
            RuntimeEvent::CellSize {
                client_id: viewer.client.get_client_id(),
                cell_size: measured_cell_size,
            },
            Instant::now(),
        ),
        viewer.build_key_press_event(build_quit_chord()),
    ];
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        leftover_events,
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert_eq!(
        viewer
            .cell_size_query
            .accept_cell_size_reply(measured_cell_size),
        (None, false),
        "the stretch took the reply instead of leaving it pending"
    );
}

#[test]
fn quitting_waits_for_a_stalled_writer_no_longer_than_the_quit_write_wait() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let (_writer_end_sender, writer_end_receiver) = mpsc::channel::<()>();
    let mut uplink = Uplink {
        uplink_writer: Some(UplinkWriter {
            request_sender: mpsc::channel().0,
            direct_request_sender: Some(request_sender),
            writer_end_receiver,
            last_written_request_id: Arc::new(AtomicU64::new(0)),
        }),
        registry: ActionRegistry::new(),
        next_request_id: FIRST_POST_ATTACH_REQUEST_ID,
        sent_placement_preview_target: None,
        is_sent_viewer_local_input_mode_on: false,
        sent_viewer_consent: ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        sent_is_terminal_focused: None,
        session_name: SessionId::new().to_string(),
        access_end_watch: AccessEndWatch::default(),
        is_linked: true,
        link_serial: 0,
        transfer_ticket: None,
        remote_link_timeout_ms: 30_000,
        paste_upload: build_test_paste_upload(),
        pane_download: PaneDownload::from_remote_session(None, build_incoming_channel().0),
        forward_job_sender: None,
        forwarded_port_reader: None,
        transfer_ticket_slot: Arc::new(std::sync::Mutex::new(None)),
        incoming_sender: build_incoming_channel().0,
        is_automatic_forwarding_on: false,
        local_echo: LocalEcho::new(false, LocalEchoMode::Auto),
        can_find_pane_links: false,
        session_os_family: OsFamily::Posix,
        waiting_link_click: None,
        session_folder_follow: None,
        session_mover: build_test_session_mover(),
        session_list_link: session_list_link::SessionListLink::default(),
        shared_sessions_base_directory: None,
        replayed_events: VecDeque::new(),
        image_cache: paint::ImageCache::new(),
        untaken_inputs: VecDeque::new(),
        offline_hold: None,
        held_input_typed_at: None,
        lost_input: LostInput::default(),
        answered_input_refusal_count: 0,
        session_clock: SessionClock::default(),
        session_answered_at: None,
        line_check: LineCheck::default(),
        link_check: None,
        server_label: None,
    };
    let quit_started_at = Instant::now();

    assert_eq!(leave_after_quit(&mut uplink), AttachmentEnding::Detached);

    let quit_duration = quit_started_at.elapsed();
    assert!(quit_duration >= MAX_QUIT_WRITE_WAIT_DURATION);
    assert!(quit_duration < MAX_QUIT_WRITE_WAIT_DURATION + Duration::from_secs(1));
}

#[test]
fn quitting_with_a_link_writes_the_quit_and_leaves_without_the_sessions_answer() {
    let mut test_control_socket = build_test_control_socket();
    let mut client = build_test_client();
    let client_id = client.get_client_id();

    assert_eq!(
        process_runtime_input_with_cell_size(
            &mut client,
            &mut test_control_socket.uplink,
            &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
            None,
            RuntimeEvent::KeyInput {
                client_id,
                key_input: crate::tests::build_key_input_for_chord(build_quit_chord()),
            },
            build_input_read_stamp(Instant::now()),
            &mut Vec::new(),
        ),
        ControlFlow::Break(())
    );
    assert_eq!(
        leave_after_quit(&mut test_control_socket.uplink),
        AttachmentEnding::Detached
    );

    let quit_request: IpcRequest = test_control_socket
        .session_connection
        .recv()
        .expect("the quit reached the socket before the client left");
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = quit_request.request_kind
    else {
        panic!("the quit goes up as a command");
    };
    assert_eq!(command_envelope.command, Command::Quit(QuitArgs::default()));
}

#[test]
fn the_quit_keybinding_ends_a_linked_attachment_at_once_as_detached() {
    // The attachment runs on its own thread, so a loop that waits for the
    // session's answer fails the wait below instead of holding the test.
    let (attachment_result_sender, attachment_result_receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut client = build_test_client();
        let client_id = client.get_client_id();
        let mut screen = build_test_screen();
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        incoming_sender
            .send(build_input_incoming(
                RuntimeEvent::KeyInput {
                    client_id,
                    key_input: crate::tests::build_key_input_for_chord(build_quit_chord()),
                },
                Instant::now(),
            ))
            .expect("the loop's channel takes it");
        let mut cell_size_query =
            terminal::CellSizeQuery::from_current_measurement(None, false, false);
        let attachment_ending = run_attachment(
            &build_local_home(),
            SessionId::new(),
            client_id,
            ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
            None,
            &mut client,
            &mut screen,
            &mut uplink,
            TEXT_ONLY_ATTACH_SETTINGS,
            &mut cell_size_query,
            &mut Vec::new(),
            incoming_sender,
            incoming_receiver,
            None,
        );
        let sent_request_kinds: Vec<IpcRequestKind> = request_receiver
            .try_iter()
            .map(|sent_request| sent_request.request_kind)
            .collect();
        let _ = attachment_result_sender.send((attachment_ending, sent_request_kinds));
    });

    let (attachment_ending, sent_request_kinds) = attachment_result_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the attachment ended without an answer from the session");

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    assert_eq!(sent_request_kinds.len(), 1);
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = &sent_request_kinds[0]
    else {
        panic!("the quit goes up as a command");
    };
    assert_eq!(command_envelope.command, Command::Quit(QuitArgs::default()));
}

#[test]
fn a_remote_viewer_with_reconnect_off_ends_at_once_when_its_link_breaks() {
    let mut client = build_test_client();
    client.client_config.should_reconnect_remote_session = false;
    let client_id = client.get_client_id();
    let mut screen = build_test_screen();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    incoming_sender
        .send(Incoming::Frame {
            connection_index: INITIAL_CONNECTION_INDEX,
            session_event_result: Err(IpcError::Disconnected),
        })
        .expect("the loop's channel takes it");
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    let attachment_ending = run_attachment(
        &build_remote_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );

    assert_eq!(attachment_ending, AttachmentEnding::ConnectionDied);
    assert_eq!(client.link_status, LinkStatus::Linked);
}

/// Run one local attachment on `screen` over `incoming_events`, then a
/// `Detached` event.
fn run_attachment_over_image_events(
    screen: &mut Screen<TestBackend>,
    incoming_events: Vec<Incoming>,
) {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    for incoming_event in incoming_events
        .into_iter()
        .chain([build_session_event_incoming(SessionEvent::Detached)])
    {
        incoming_sender
            .send(incoming_event)
            .expect("the loop's channel takes it");
    }
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    let attachment_ending = run_attachment(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
}

/// The session event `session_event` on the first connection.
pub(super) fn build_session_event_incoming(session_event: SessionEvent) -> Incoming {
    Incoming::Frame {
        connection_index: INITIAL_CONNECTION_INDEX,
        session_event_result: Ok(session_event),
    }
}

/// The transfer of the 2×1 image `image_content_id`, whose RGBA bytes are 8.
fn build_two_pixel_image_transfer(image_content_id: u64) -> FrameImageTransfer {
    FrameImageTransfer {
        image_content_id,
        image_record: FrameImageRecordHeader {
            protocol: FrameGraphicsProtocol::Kitty,
            pixel_width: 2,
            pixel_height: 1,
            image_action: FrameImageAction::TransmitAndDisplay,
            display: FrameImageDisplay::default(),
            anchor_cell: (0, 0),
        },
        image_byte_count: 8,
    }
}

#[test]
fn the_encode_cache_leaves_room_for_the_image_bytes_each_session_event_leaves_held() {
    let mut started_transfer_screen = build_test_screen();
    run_attachment_over_image_events(
        &mut started_transfer_screen,
        vec![build_session_event_incoming(
            SessionEvent::ImageContentStart {
                image_transfer: build_two_pixel_image_transfer(1),
            },
        )],
    );
    let mut reset_cache_screen = build_test_screen();
    run_attachment_over_image_events(
        &mut reset_cache_screen,
        vec![
            build_session_event_incoming(SessionEvent::ImageContentStart {
                image_transfer: build_two_pixel_image_transfer(1),
            }),
            build_session_event_incoming(SessionEvent::ImageCacheReset),
        ],
    );

    assert_eq!(
        started_transfer_screen
            .image_output_state
            .get_held_image_byte_count(),
        8
    );
    assert_eq!(
        reset_cache_screen
            .image_output_state
            .get_held_image_byte_count(),
        0
    );
}

#[test]
fn a_released_image_leaves_the_encode_cache_and_gives_its_bytes_back() {
    let mut screen = build_test_screen();
    screen
        .image_output_state
        .keep_kitty_payload(1, Arc::from(vec![1, 2, 3]));
    screen
        .image_output_state
        .keep_kitty_payload(2, Arc::from(vec![4, 5, 6]));

    run_attachment_over_image_events(
        &mut screen,
        vec![
            build_session_event_incoming(SessionEvent::ImageContentStart {
                image_transfer: build_two_pixel_image_transfer(1),
            }),
            Incoming::ImageChunk {
                connection_index: INITIAL_CONNECTION_INDEX,
                image_chunk_frame: build_image_chunk_frame(1, 0, true, &[7; 8]),
            },
            build_session_event_incoming(SessionEvent::ImageContentReleased {
                image_content_ids: vec![1],
            }),
        ],
    );

    assert_eq!(
        screen
            .image_output_state
            .list_kept_kitty_payload_content_ids(),
        [2]
    );
    assert_eq!(screen.image_output_state.get_held_image_byte_count(), 0);
}

#[test]
fn leaving_while_reconnecting_exits_zero() {
    let report_result = report_attachment_ending(
        &build_local_home(),
        AttachmentEnding::LeftWhileReconnecting,
        SessionId::new(),
        None,
    );

    report_result.expect("leaving while reconnecting is no error");
}

#[test]
fn incoming_batch_leaves_events_past_the_per_pass_limit_queued() {
    let (incoming_sender, incoming_receiver) = mpsc::channel();
    for _ in 0..MAX_INCOMING_EVENT_COUNT_PER_PASS {
        incoming_sender
            .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
            .expect("the test receiver is open");
    }
    let client_id = ClientId::new();
    incoming_sender
        .send(build_input_incoming(
            RuntimeEvent::Resize {
                client_id,
                viewport_size: Size {
                    column_count: 90,
                    row_count: 30,
                },
                pane_area: None,
                can_pan_panes: false,
                cell_size: None,
            },
            Instant::now(),
        ))
        .expect("the test receiver is open");

    let (incoming_events, deferred_incoming_event) = build_incoming_batch(None, &incoming_receiver);

    assert_eq!(incoming_events.len(), MAX_INCOMING_EVENT_COUNT_PER_PASS);
    let None = deferred_incoming_event else {
        panic!("a full event-count batch must leave the next event in the channel");
    };
    for incoming_event in incoming_events {
        let Incoming::Input(terminal_input) = incoming_event else {
            panic!("the batch contained a session event");
        };
        match terminal_input.runtime_events.as_slice() {
            [RuntimeEvent::Quit] => {}
            unexpected_runtime_events => {
                panic!("the batch contained {unexpected_runtime_events:?}")
            }
        }
    }
    let remaining_incoming_event = incoming_receiver
        .try_recv()
        .expect("the event past the count limit remains queued");
    let Incoming::Input(terminal_input) = remaining_incoming_event else {
        panic!("the remaining event came from the session");
    };
    match terminal_input.runtime_events.as_slice() {
        [RuntimeEvent::Resize {
            client_id: actual_client_id,
            viewport_size,
            pane_area,
            can_pan_panes: false,
            cell_size,
        }] => {
            assert_eq!(*actual_client_id, client_id);
            assert_eq!(
                *viewport_size,
                Size {
                    column_count: 90,
                    row_count: 30
                }
            );
            assert_eq!(*pane_area, None);
            assert_eq!(*cell_size, None);
        }
        unexpected_runtime_events => {
            panic!("the remaining events were {unexpected_runtime_events:?}")
        }
    }
    assert_eq!(
        incoming_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn incoming_queue_stops_producers_at_its_fixed_capacity() {
    assert_eq!(INCOMING_QUEUE_CAPACITY, 16);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    for _ in 0..INCOMING_QUEUE_CAPACITY {
        incoming_sender
            .try_send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
            .expect("an event inside the queue limit fits");
    }
    let client_id = ClientId::new();
    let rejected_send_result = incoming_sender.try_send(build_input_incoming(
        RuntimeEvent::Resize {
            client_id,
            viewport_size: Size {
                column_count: 90,
                row_count: 30,
            },
            pane_area: None,
            can_pan_panes: false,
            cell_size: None,
        },
        Instant::now(),
    ));

    let Err(mpsc::TrySendError::Full(Incoming::Input(terminal_input))) = rejected_send_result
    else {
        panic!("the event past the queue limit was not returned as full");
    };
    let [RuntimeEvent::Resize {
        client_id: actual_client_id,
        viewport_size,
        pane_area,
        can_pan_panes: false,
        cell_size,
    }] = terminal_input.runtime_events.as_slice()
    else {
        panic!("the full queue returned another event");
    };
    assert_eq!(*actual_client_id, client_id);
    assert_eq!(
        *viewport_size,
        Size {
            column_count: 90,
            row_count: 30
        }
    );
    assert_eq!(*pane_area, None);
    assert_eq!(*cell_size, None);
    for _ in 0..INCOMING_QUEUE_CAPACITY {
        let Incoming::Input(terminal_input) = incoming_receiver
            .try_recv()
            .expect("each accepted event remains queued")
        else {
            panic!("the queue contained a session event");
        };
        let [RuntimeEvent::Quit] = terminal_input.runtime_events.as_slice() else {
            panic!("the queue contained another input event");
        };
    }
    assert_eq!(
        incoming_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn terminal_input_queue_stops_the_reader_at_its_fixed_capacity() {
    assert_eq!(INCOMING_QUEUE_CAPACITY, 16);
    let (input_sender, input_receiver) = build_input_channel();
    let read_at = Instant::now();
    for _ in 0..INCOMING_QUEUE_CAPACITY {
        input_sender
            .try_send(TerminalInput {
                runtime_events: vec![RuntimeEvent::Quit],
                read_stamp: build_input_read_stamp(read_at),
            })
            .expect("an input event inside the queue limit fits");
    }
    let client_id = ClientId::new();
    let resized_viewport_size = Size {
        column_count: 90,
        row_count: 30,
    };
    let rejected_send_result = input_sender.try_send(TerminalInput {
        runtime_events: vec![RuntimeEvent::Resize {
            client_id,
            viewport_size: resized_viewport_size,
            pane_area: None,
            can_pan_panes: false,
            cell_size: None,
        }],
        read_stamp: build_input_read_stamp(read_at),
    });

    let Err(mpsc::TrySendError::Full(TerminalInput {
        runtime_events: rejected_runtime_events,
        read_stamp: rejected_read_stamp,
    })) = rejected_send_result
    else {
        panic!("the input event past the queue limit was not returned as full");
    };
    let [RuntimeEvent::Resize {
        client_id: actual_client_id,
        viewport_size,
        pane_area,
        can_pan_panes: false,
        cell_size,
    }] = rejected_runtime_events.as_slice()
    else {
        panic!(
            "the input past the queue limit holds its one resize, not {rejected_runtime_events:?}"
        );
    };
    assert_eq!(*actual_client_id, client_id);
    assert_eq!(*viewport_size, resized_viewport_size);
    assert_eq!(*pane_area, None);
    assert_eq!(*cell_size, None);
    assert_eq!(rejected_read_stamp, build_input_read_stamp(read_at));
    for _ in 0..INCOMING_QUEUE_CAPACITY {
        let terminal_input = input_receiver
            .try_recv()
            .expect("each accepted input remains queued");
        let [RuntimeEvent::Quit] = terminal_input.runtime_events.as_slice() else {
            panic!("the input queue contained another event");
        };
        assert_eq!(terminal_input.read_stamp, build_input_read_stamp(read_at));
    }
    assert_eq!(
        input_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn incoming_batch_defers_an_image_chunk_past_the_byte_limit() {
    let (incoming_sender, incoming_receiver) = mpsc::channel();
    let chunk_byte_count = MAX_INCOMING_IMAGE_BYTE_COUNT_PER_BATCH / 2 + 1;
    let first_chunk_frame = koshi_test_support::fixtures::build_image_chunk_frame(
        7,
        0,
        false,
        &vec![1; chunk_byte_count],
    );
    let second_chunk_frame = koshi_test_support::fixtures::build_image_chunk_frame(
        7,
        u64::try_from(chunk_byte_count).expect("the chunk length fits an offset"),
        true,
        &vec![2; chunk_byte_count],
    );
    incoming_sender
        .send(Incoming::ImageChunk {
            connection_index: 0,
            image_chunk_frame: first_chunk_frame.clone(),
        })
        .expect("the first image chunk is queued");
    incoming_sender
        .send(Incoming::ImageChunk {
            connection_index: 0,
            image_chunk_frame: second_chunk_frame.clone(),
        })
        .expect("the second image chunk is queued");
    let first_incoming_frame = incoming_receiver
        .try_recv()
        .expect("the first image chunk is available");

    let (incoming_events, deferred_incoming_event) =
        build_incoming_batch(Some(first_incoming_frame), &incoming_receiver);

    assert_eq!(incoming_events.len(), 1);
    let mut incoming_event_iterator = incoming_events.into_iter();
    let Some(Incoming::ImageChunk {
        connection_index,
        image_chunk_frame,
    }) = incoming_event_iterator.next()
    else {
        panic!("the batch did not contain the first image chunk");
    };
    assert_eq!(connection_index, 0);
    assert_eq!(image_chunk_frame, first_chunk_frame);
    assert_eq!(incoming_event_iterator.next().map(|_| ()), None);
    let Some(Incoming::ImageChunk {
        connection_index,
        image_chunk_frame,
    }) = deferred_incoming_event
    else {
        panic!("the second image chunk was not deferred");
    };
    assert_eq!(connection_index, 0);
    assert_eq!(image_chunk_frame, second_chunk_frame);
    assert_eq!(
        incoming_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_new_connection_is_told_the_size_the_terminal_is_now() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    report_terminal_size(&mut client, &mut uplink);

    let request = request_receiver.try_recv().expect("the size was reported");
    assert_eq!(request.request_id, FIRST_POST_ATTACH_REQUEST_ID);
    let IpcRequestKind::Resize {
        viewport_size,
        pane_area,
        can_pan_panes,
        cell_size,
    } = request.request_kind
    else {
        panic!("expected a Resize, got {:?}", request.request_kind);
    };
    assert_eq!(
        viewport_size,
        client.get_viewport_size(),
        "the session is told the size the viewer holds"
    );
    assert_eq!(
        pane_area,
        Some(compute_core_pane_area(client.get_viewport_size())),
        "this client reports the pane area left by the built-in rows"
    );
    assert_eq!(cell_size, None);
    assert!(!can_pan_panes, "a terminal client pans no pane");
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty),
        "the size is reported once"
    );
}

#[test]
fn a_new_connection_reports_a_measured_cell_size() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let measured_cell_size = koshi_core::geometry::PixelCellSize::from_pixel_dimensions(10, 20)
        .expect("positive cell dimensions");
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, true, false);

    report_terminal_size_with_cell_size(
        &mut client,
        &mut uplink,
        &mut cell_size_query,
        Some(measured_cell_size),
    );

    let request = request_receiver.try_recv().expect("the size was reported");
    let IpcRequestKind::Resize { cell_size, .. } = request.request_kind else {
        panic!("expected a Resize, got {:?}", request.request_kind);
    };
    assert_eq!(cell_size, Some(measured_cell_size));
}

#[test]
fn a_pass_that_moves_nothing_leaves_what_the_viewer_paints_alone() {
    // The repaint fires on a difference, so two reads of one unchanged viewer
    // are equal.
    let client = build_test_client();
    let render_snapshot = build_render_snapshot(&build_received_painted_frame(
        build_test_painted_frame_with_lock_mode(LockMode::Normal),
    ));
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;

    assert_eq!(
        ViewerPaint::from_client(
            &client,
            active_tab_id,
            &render_snapshot,
            &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
        ),
        ViewerPaint::from_client(
            &client,
            active_tab_id,
            &render_snapshot,
            &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
        )
    );
}

/// How long a test waits for the reader thread to forward a frame before it
/// fails.
const FRAME_READ_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// A live event stream: the session end that writes frames, and both halves of
/// the client end. The frame-reader thread owns the reading half, and the
/// caller holds the writing half.
///
/// The accept runs on its own thread while this thread connects.
fn build_test_event_stream() -> (Connection, FrameReader, FrameWriter) {
    // On Unix the address is a socket-file path under `/tmp`. On Windows it is
    // a pipe name, and the directory is unused. A new session id makes each
    // address unique.
    #[cfg(unix)]
    let socket_directory = std::path::PathBuf::from("/tmp");
    #[cfg(windows)]
    let socket_directory = std::env::temp_dir();
    let socket_address = compute_socket_address(&socket_directory, SessionId::new());
    let listener = Listener::bind(&socket_address).expect("bind the event stream");
    let accept_thread = thread::spawn(move || listener.accept().expect("accept the connection"));
    let client_connection =
        Connection::connect(&socket_address).expect("connect to the event stream");
    let session_connection = accept_thread.join().expect("the accepting thread finished");
    let (frame_reader, frame_writer) = client_connection.split();
    (session_connection, frame_reader, frame_writer)
}

#[test]
fn a_frame_this_build_has_no_name_for_is_stepped_over_and_the_next_one_arrives() {
    // The reader steps over a frame this build has no name for and forwards the
    // frame after it.
    let (mut session_connection, frame_reader, _frame_writer) = build_test_event_stream();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    spawn_frame_reader(frame_reader, 4, incoming_sender);

    let image_release_event = SessionEvent::ImageContentReleased {
        image_content_ids: vec![7],
    };
    session_connection
        .send(&serde_json::json!({ "Floating": { "pane_id": 1 } }))
        .expect("write a frame this build has no name for");
    session_connection
        .send(&image_release_event)
        .expect("write the frame after it, which this build has");

    let Incoming::Frame {
        connection_index,
        session_event_result,
    } = incoming_receiver
        .recv_timeout(FRAME_READ_TIMEOUT_DURATION)
        .expect("the reader forwarded a frame")
    else {
        panic!("the reader forwards frames, never terminal input");
    };
    assert_eq!(
        connection_index, 4,
        "the frame names the connection it was read on"
    );
    assert_eq!(
        session_event_result.expect("the frame after the unknown one decoded"),
        image_release_event,
        "the frame after the one this build cannot name is the first the loop is handed",
    );
}

#[test]
fn the_reader_applies_a_painted_update_and_ends_at_a_binary_frame_that_does_not_read() {
    // A binary frame of kind 9 is stepped over. The parts of a painted update
    // reach the loop as one applied update, the JSON frame after them arrives,
    // and a binary frame with no kind byte is a failed read that ends the
    // reader.
    let (session_connection, frame_reader, _frame_writer) = build_test_event_stream();
    let (_session_reader, mut session_writer) = session_connection.split();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    spawn_frame_reader(frame_reader, 4, incoming_sender);
    let painted_frame = build_test_painted_frame();
    let render_snapshot =
        build_render_snapshot(&build_received_painted_frame(painted_frame.clone()));
    let part_payloads = PaintedUpdateSender::new()
        .build_update_frames(&render_snapshot, &painted_frame, false)
        .expect("the painted update fits the frame cap")
        .expect("the first update of a connection is sent");
    let image_release_event = SessionEvent::ImageContentReleased {
        image_content_ids: vec![7],
    };

    session_writer
        .send_binary(&[9, 0, 0])
        .expect("write a binary frame of a kind this build does not have");
    for part_payload in &part_payloads {
        session_writer
            .send_binary(part_payload)
            .expect("write a part of the painted update");
    }
    session_writer
        .send(&image_release_event)
        .expect("write the JSON frame after the update");
    session_writer
        .send_binary(&[])
        .expect("write a binary frame with no kind byte");

    let Incoming::Painted {
        connection_index,
        received_painted_frame,
    } = incoming_receiver
        .recv_timeout(FRAME_READ_TIMEOUT_DURATION)
        .expect("the reader forwarded the update")
    else {
        panic!("the first frame the loop is handed is the painted update");
    };
    assert_eq!(connection_index, 4);
    assert_eq!(
        *received_painted_frame,
        build_received_painted_frame(painted_frame)
    );
    let Incoming::Frame {
        connection_index,
        session_event_result,
    } = incoming_receiver
        .recv_timeout(FRAME_READ_TIMEOUT_DURATION)
        .expect("the reader forwarded the JSON frame")
    else {
        panic!("the second frame the loop is handed is the JSON frame");
    };
    assert_eq!(connection_index, 4);
    assert_eq!(
        session_event_result.expect("the JSON frame decoded"),
        image_release_event
    );
    let Incoming::Frame {
        connection_index,
        session_event_result: Err(IpcError::MalformedFrame { error_detail }),
    } = incoming_receiver
        .recv_timeout(FRAME_READ_TIMEOUT_DURATION)
        .expect("the reader forwarded the failed read")
    else {
        panic!("the third frame the loop is handed is the failed read");
    };
    assert_eq!(connection_index, 4);
    assert_eq!(error_detail, "the binary frame holds no kind byte");
    assert_eq!(
        incoming_receiver
            .recv_timeout(FRAME_READ_TIMEOUT_DURATION)
            .err(),
        Some(mpsc::RecvTimeoutError::Disconnected),
        "the reader ends after the failed read"
    );
}

#[test]
fn a_session_id_reads_as_an_id_and_every_other_value_as_a_display_name() {
    let session_id = SessionId::new();

    assert_eq!(
        build_session_selector(&session_id.to_string()),
        SessionSelector::SessionId(session_id),
        "a `session-<uuid>` value names the id"
    );
    assert_eq!(
        build_session_selector(&session_id.get_uuid().to_string()),
        SessionSelector::SessionId(session_id),
        "a bare UUID names the same id"
    );
    assert_eq!(
        build_session_selector("quiet-lake"),
        SessionSelector::SessionName(String::from("quiet-lake"))
    );
    assert_eq!(
        build_session_selector(""),
        SessionSelector::SessionName(String::new()),
        "an empty value is a display name the far side matches nothing against"
    );
    assert_eq!(
        build_session_selector("session-not-a-uuid"),
        SessionSelector::SessionName(String::from("session-not-a-uuid")),
        "the `session-` prefix alone does not make a value an id"
    );
}

#[test]
fn a_number_too_large_to_parse_is_refused_like_any_other_line() {
    let session_rows = [build_test_session_row("a")];
    let selection_error = parse_session_selection(session_rows.len(), "99999999999999999999999999")
        .expect_err("a number past the end of `usize` names no listed row");

    assert_eq!(
        selection_error.to_string(),
        "invalid arguments: `99999999999999999999999999` is not one of the listed sessions. Expected a number 1 to 1."
    );
    assert_eq!(
        CliExitCode::from(&selection_error),
        CliExitCode::UsageOrConfig
    );
}

#[test]
fn spaces_around_the_typed_number_still_pick_that_row() {
    let session_rows = [build_test_session_row("a"), build_test_session_row("b")];

    assert_eq!(
        parse_session_selection(session_rows.len(), "  2  \n")
            .expect("the trimmed line names row 2"),
        1
    );
}

/// The redraw interval of a placement animation at `max-frames-per-second 60`.
const FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND: Duration = Duration::from_nanos(16_666_667);

/// Two frames of one tab. The first has `left_pane_id` at columns `0..39` and
/// `right_pane_id` at columns `41..80`. The second has the two panes swapped.
fn build_swapped_pane_frames(
    left_pane_id: PaneId,
    right_pane_id: PaneId,
) -> (PaintedFrame, PaintedFrame) {
    let left_outer_rect = Rect::from_origin_and_size(
        Point { column: 0, row: 0 },
        Size {
            column_count: 39,
            row_count: 22,
        },
    );
    let right_outer_rect = Rect::from_origin_and_size(
        Point { column: 41, row: 0 },
        Size {
            column_count: 39,
            row_count: 22,
        },
    );
    let build_frame_slot = |pane_id, outer_rect: Rect| FrameSlot {
        pane_id,
        outer_rect,
        content_rect: Some(outer_rect.compute_inner_with_border()),
        is_visible: true,
        is_suppressed: false,
    };
    let mut initial_frame = build_test_painted_frame();
    initial_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots = vec![
        build_frame_slot(left_pane_id, left_outer_rect),
        build_frame_slot(right_pane_id, right_outer_rect),
    ];
    let mut committed_frame = initial_frame.clone();
    committed_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots = vec![
        build_frame_slot(left_pane_id, right_outer_rect),
        build_frame_slot(right_pane_id, left_outer_rect),
    ];
    committed_frame
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = Some(build_last_pane_placement(CommandId::new()));
    (initial_frame, committed_frame)
}

/// Paint the first of [`build_swapped_pane_frames`] at `started_at`. Returns the
/// tab id, the first frame's active tab, and the committed frame.
fn paint_initial_swapped_pane_frame(
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    started_at: Instant,
) -> (TabId, TabSnapshot, RenderSnapshot) {
    let (initial_frame, committed_frame) = build_swapped_pane_frames(PaneId::new(), PaneId::new());
    let initial_render_snapshot =
        build_render_snapshot(&build_received_painted_frame(initial_frame.clone()));
    screen.pending_snapshot = Some(initial_render_snapshot.clone());
    screen
        .commit_pending_snapshot(client, started_at)
        .expect("the first frame paints");
    (
        initial_frame.client_snapshot.active_tab_id,
        initial_render_snapshot.session_snapshot.active_tab_snapshot,
        build_render_snapshot(&build_received_painted_frame(committed_frame.clone())),
    )
}

/// Return the outer and content rects of each pane `screen` drew last, in slot order.
fn list_shown_pane_rects<B: Backend>(screen: &Screen<B>) -> Vec<(Rect, Option<Rect>)> {
    screen
        .shown_tab_snapshot
        .as_ref()
        .expect("the screen drew a tab")
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| (pane_slot.outer_rect, pane_slot.content_rect))
        .collect()
}

#[test]
fn another_viewers_accepted_swap_slides_both_panes_to_their_new_rects() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let committed_tab_snapshot = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();

    screen.pending_snapshot = Some(committed_snapshot);
    let committed_mouse_frame = screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");
    assert_eq!(
        screen.shown_tab_snapshot,
        Some(TabSnapshot {
            last_pane_placement: committed_tab_snapshot.last_pane_placement.clone(),
            ..initial_tab_snapshot
        }),
        "the slide starts from the rects already on screen"
    );
    assert_eq!(
        committed_mouse_frame.session_snapshot.active_tab_snapshot, committed_tab_snapshot,
        "mouse input is placed against the committed rects during the slide"
    );

    let halfway_time = started_at + Duration::from_millis(80);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        Some(FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND)
    );
    let halfway_mouse_frame = screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the slide repaints without a session frame");
    assert_eq!(
        halfway_mouse_frame.session_snapshot.active_tab_snapshot,
        committed_tab_snapshot
    );
    let pane_size = Size {
        column_count: 39,
        row_count: 22,
    };
    let content_size = Size {
        column_count: 37,
        row_count: 20,
    };
    assert_eq!(
        list_shown_pane_rects(&screen),
        vec![
            (
                Rect::from_origin_and_size(Point { column: 36, row: 0 }, pane_size),
                Some(Rect::from_origin_and_size(
                    Point { column: 37, row: 1 },
                    content_size
                )),
            ),
            (
                Rect::from_origin_and_size(Point { column: 5, row: 0 }, pane_size),
                Some(Rect::from_origin_and_size(
                    Point { column: 6, row: 1 },
                    content_size
                )),
            ),
        ],
        "80 ms into 160 ms the ease-out has covered 0.875 of each 41-column move"
    );

    let end_time = started_at + SLIDE_DURATION;
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            end_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        Some(Duration::ZERO)
    );
    screen
        .refresh_at(&mut client, Some(active_tab_id), end_time)
        .expect("the slide's last repaint draws the committed rects");
    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&committed_tab_snapshot)
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            end_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
    assert_eq!(
        screen.refresh_at(
            &mut client,
            Some(active_tab_id),
            end_time + FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None,
        "a finished slide draws nothing more"
    );
}

#[test]
fn a_committed_frame_with_no_new_placement_draws_the_new_rects_at_once() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, _, mut committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = None;
    let committed_tab_snapshot = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();

    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");

    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&committed_tab_snapshot)
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

#[test]
fn reduced_motion_draws_another_viewers_accepted_placement_at_once() {
    let mut client = build_test_client();
    client.client_config.should_reduce_motion = true;
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, _, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let committed_tab_snapshot = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();

    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");

    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&committed_tab_snapshot)
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

#[test]
fn a_frame_for_another_tab_during_a_committed_placement_slide_draws_that_tab_at_once() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, _, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");
    let other_tab_render_snapshot =
        build_render_snapshot(&build_received_painted_frame(build_test_painted_frame()));
    let other_active_tab_snapshot = other_tab_render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();

    let halfway_time = started_at + Duration::from_millis(80);
    screen.pending_snapshot = Some(other_tab_render_snapshot);
    screen
        .commit_pending_snapshot(&mut client, halfway_time)
        .expect("the other tab's frame paints");

    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&other_active_tab_snapshot)
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

/// Run an attachment that paints the two swapped-pane frames. The session
/// detaches the viewer once it has drawn a third frame whose cells equal a
/// fresh viewer's draw of the second frame. Returns the draw count, the
/// tab drawn last, and the second frame's tab.
fn run_attachment_with_committed_swap() -> (usize, Option<TabSnapshot>, TabSnapshot) {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let session_id = SessionId::new();
    let left_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let (mut initial_frame, mut committed_frame) =
        build_swapped_pane_frames(left_pane_id, right_pane_id);
    for painted_frame in [&mut initial_frame, &mut committed_frame] {
        painted_frame.session_snapshot.session_id = session_id;
        painted_frame.client_snapshot.client_id = client_id;
    }
    let committed_render_snapshot =
        build_render_snapshot(&build_received_painted_frame(committed_frame.clone()));
    let committed_layout_buffer = build_reference_drawn_buffer(&committed_render_snapshot);
    let committed_tab_snapshot = committed_render_snapshot
        .session_snapshot
        .active_tab_snapshot;
    client.set_session_id(session_id);
    let draw_count = Arc::new(AtomicUsize::new(0));
    let failing_backend = FailingBackend::from_terminal_size_with_draw_count(
        TEST_VIEWPORT_SIZE,
        Arc::clone(&draw_count),
    );
    let drawn_buffer = failing_backend.share_drawn_buffer();
    let mut screen = Screen::from_backend_and_viewport_size(failing_backend, TEST_VIEWPORT_SIZE);
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let producer_sender = incoming_sender.clone();
    let producer_draw_count = Arc::clone(&draw_count);
    let producer_thread = thread::spawn(move || -> Result<(), String> {
        producer_sender
            .send(Incoming::Painted {
                connection_index: INITIAL_CONNECTION_INDEX,
                received_painted_frame: Box::new(build_received_painted_frame(initial_frame)),
            })
            .map_err(|send_error| send_error.to_string())?;
        if !wait_for_draw_count(&producer_draw_count, 1) {
            let _ = producer_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            return Err(String::from("the first frame was not drawn"));
        }
        producer_sender
            .send(Incoming::Painted {
                connection_index: INITIAL_CONNECTION_INDEX,
                received_painted_frame: Box::new(build_received_painted_frame(committed_frame)),
            })
            .map_err(|send_error| send_error.to_string())?;
        if !wait_for_draw_count(&producer_draw_count, 2) {
            let _ = producer_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            return Err(String::from("the committed frame was not drawn"));
        }
        if !wait_for_drawn_buffer(
            &producer_draw_count,
            3,
            &drawn_buffer,
            &committed_layout_buffer,
        ) {
            let _ = producer_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            return Err(String::from(
                "the slide did not end on the committed layout",
            ));
        }
        producer_sender
            .send(build_session_event_incoming(SessionEvent::Detached))
            .map_err(|send_error| send_error.to_string())
    });
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let attachment_ending = run_attachment(
        &build_local_home(),
        session_id,
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );
    producer_thread
        .join()
        .expect("the frame producer finished")
        .expect("the attachment drew both frames");
    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    (
        draw_count.load(Ordering::Relaxed),
        screen.shown_tab_snapshot.clone(),
        committed_tab_snapshot,
    )
}

#[test]
fn an_attached_viewer_slides_a_placement_another_viewer_committed() {
    let (draw_count, shown_tab_snapshot, committed_tab_snapshot) =
        run_attachment_with_committed_swap();

    assert!(
        draw_count >= 3,
        "the first frame, the committed frame at the slide's start, and the slide \
         frames its timer draws with no new session event; got {draw_count}"
    );
    assert_eq!(shown_tab_snapshot, Some(committed_tab_snapshot));
}

#[test]
fn a_connection_reset_ends_a_committed_placement_slide() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, _, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let committed_tab_snapshot = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();
    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");

    screen.reset_connection();

    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
    screen.pending_snapshot = screen.last_snapshot.clone();
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints again");
    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&committed_tab_snapshot),
        "the frame on the screen before the reset starts no slide"
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

#[test]
fn a_placement_whose_frame_keeps_every_rect_starts_no_slide() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);

    let mut unchanged_snapshot = screen.last_snapshot.clone().expect("the initial frame");
    unchanged_snapshot
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = Some(build_last_pane_placement(CommandId::new()));
    screen.pending_snapshot = Some(unchanged_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the unchanged frame paints");

    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&TabSnapshot {
            last_pane_placement: screen.last_snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .session_snapshot
                    .active_tab_snapshot
                    .last_pane_placement
                    .clone()
            }),
            ..initial_tab_snapshot
        })
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None,
        "a frame with the rects already on screen schedules no slide repaint"
    );
}

/// `tab_snapshot` as a placement preview's tab: the tree puts its panes side
/// by side in slot order, a one-pane tab is that pane alone, and no pane is in
/// the focus history.
fn build_frame_placement_tab_snapshot(tab_snapshot: TabSnapshot) -> PlacementTabSnapshot {
    let pane_ids = tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| pane_slot.pane_id)
        .collect::<Vec<_>>();
    let layout_tree = match pane_ids.as_slice() {
        [pane_id] => LayoutNode::Pane(*pane_id),
        _ => LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            pane_ids.into_iter().map(LayoutNode::Pane).collect(),
        )),
    };
    PlacementTabSnapshot {
        layout_tree,
        focus_history: Vec::new(),
        tab_snapshot,
    }
}

/// Put `client` in pane placement mode for `source_pane_id` on the active tab
/// of `frame_snapshot`, until Esc and with no target, holding an available
/// preview that shows that tab as the frame draws it
/// ([`build_frame_placement_tab_snapshot`]). Returns the held preview.
fn hold_same_tab_placement_preview(
    client: &mut Client,
    frame_snapshot: &RenderSnapshot,
    source_pane_id: PaneId,
) -> Arc<PlacementPreview> {
    let tab_snapshot = frame_snapshot.session_snapshot.active_tab_snapshot.clone();
    let active_tab_id = tab_snapshot.tab_id;
    let tab_size = tab_snapshot.layout_area.solved_size;
    let placement_preview = Arc::new(PlacementPreview::Available(Box::new(PlacementSnapshot {
        source_pane_id,
        source: PlacementSource::Tiled(Box::new(build_frame_placement_tab_snapshot(tab_snapshot))),
        destination_tab_id: active_tab_id,
        destination_tab_snapshot: None,
        pane_sizing: koshi_layout::solver::PaneSizing::default(),
        insertion_tab_sizes: koshi_layout::placement::PlacementTabSizes {
            destination_tab_size: Some(tab_size),
            source_tab_size: None,
        },
        swap_tab_sizes: Vec::new(),
    })));
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
    client.placement_state.placement_preview = Some(Arc::clone(&placement_preview));
    placement_preview
}

/// The tab `placement_preview` shows as it is.
///
/// # Panics
/// When the preview is unavailable or shows no tab.
fn get_displayed_tab_snapshot(placement_preview: &PlacementPreview) -> &PlacementTabSnapshot {
    placement_preview
        .find_placement_snapshot()
        .and_then(PlacementSnapshot::find_displayed_tab_snapshot)
        .expect("the preview shows a tab")
}

/// Paint the initial swapped-pane frame at `started_at`, then put `client` in
/// pane placement mode with a new floating pane as the source over the active
/// tab and no target, holding that pane's available preview of the active tab
/// as the frame draws it. Returns the active tab id, the first tiled pane's id,
/// and the held preview.
fn select_floating_placement_source(
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    started_at: Instant,
) -> (TabId, PaneId, Arc<PlacementPreview>) {
    let (active_tab_id, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(client, screen, started_at);
    let floating_slot_pane_id = PaneId::new();
    let target_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let tab_size = initial_tab_snapshot.layout_area.solved_size;
    let placement_preview = Arc::new(PlacementPreview::Available(Box::new(PlacementSnapshot {
        source_pane_id: floating_slot_pane_id,
        source: PlacementSource::Floating,
        destination_tab_id: active_tab_id,
        destination_tab_snapshot: Some(build_frame_placement_tab_snapshot(initial_tab_snapshot)),
        pane_sizing: koshi_layout::solver::PaneSizing::default(),
        insertion_tab_sizes: koshi_layout::placement::PlacementTabSizes {
            destination_tab_size: Some(tab_size),
            source_tab_size: None,
        },
        swap_tab_sizes: Vec::new(),
    })));
    client.placement_state.placement_preview = Some(Arc::clone(&placement_preview));
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id: floating_slot_pane_id,
        source_tab_id: None,
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
    (active_tab_id, target_pane_id, placement_preview)
}

#[test]
fn a_floating_placement_source_paints_the_tab_as_it_is_until_it_selects_a_target() {
    let mut client = build_test_client();
    client.client_config.should_reduce_motion = true;
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, target_pane_id, placement_preview) =
        select_floating_placement_source(&mut client, &mut screen, started_at);

    screen.refresh_at(&mut client, Some(active_tab_id), started_at);
    assert_eq!(
        screen.shown_placement_display,
        Some(PlacementDisplay {
            placement_preview: Arc::clone(&placement_preview),
            displayed_tab_snapshot: get_displayed_tab_snapshot(&placement_preview)
                .tab_snapshot
                .clone(),
        })
    );

    let placement_target = TiledPlacementTarget::Split {
        destination_tab_id: active_tab_id,
        anchor: PanePlacementAnchor::Pane(target_pane_id),
        direction: Direction::Right,
    };
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .placement_target = Some(placement_target.clone());
    screen.refresh_at(&mut client, Some(active_tab_id), started_at);
    let placed_tab_snapshot = placement_preview
        .find_placement_snapshot()
        .and_then(|placement_snapshot| {
            placement_snapshot
                .build_placed_preview(&placement_target)
                .ok()
        })
        .expect("the tab takes the floating pane")
        .placed_tab_snapshot;
    assert_eq!(
        screen.shown_placement_display,
        Some(PlacementDisplay {
            placement_preview,
            displayed_tab_snapshot: placed_tab_snapshot.tab_snapshot,
        }),
        "the selected target draws the tab with the floating pane placed"
    );
}

#[test]
fn a_floating_source_target_with_no_room_paints_the_tab_as_it_is_and_names_the_refusal() {
    let mut client = build_test_client();
    client.client_config.should_reduce_motion = true;
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, target_pane_id, placement_preview) =
        select_floating_placement_source(&mut client, &mut screen, started_at);
    let floating_slot_pane_id = client
        .get_placement_source_pane_id()
        .expect("the floating pane is the source");
    screen
        .last_snapshot
        .as_mut()
        .expect("the first frame painted")
        .session_snapshot
        .tabs_metadata = vec![TabMetadata {
        tab_id: active_tab_id,
        tab_name: "main".to_string(),
        tab_index: 0,
        is_active: true,
        has_waiting_pane: false,
        pane_name: None,
        pane_folder: None,
    }];
    let mut placement_snapshot = placement_preview
        .find_placement_snapshot()
        .expect("the preview is available")
        .clone();
    placement_snapshot.insertion_tab_sizes.destination_tab_size = Some(NO_ROOM_TAB_SIZE);
    let refused_placement_preview =
        Arc::new(PlacementPreview::Available(Box::new(placement_snapshot)));
    client.placement_state.placement_preview = Some(Arc::clone(&refused_placement_preview));
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .placement_target = Some(TiledPlacementTarget::Split {
        destination_tab_id: active_tab_id,
        anchor: PanePlacementAnchor::Pane(target_pane_id),
        direction: Direction::Right,
    });

    let expected_placement_display = PlacementDisplay {
        placement_preview: Arc::clone(&refused_placement_preview),
        displayed_tab_snapshot: get_displayed_tab_snapshot(&refused_placement_preview)
            .tab_snapshot
            .clone(),
    };
    let expected_placement_presentation = PanePlacementPresentation {
        source_pane_id: floating_slot_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: PanePlacementMessage {
            full_text: "Moving pane cannot go there".to_string(),
            compact_text: "Moving pane",
            detail_text: Some("Choose another place · Esc to cancel".to_string()),
        },
        target_message: Some(PanePlacementMessage {
            full_text: "No room for this pane in tab 1".to_string(),
            compact_text: "No room",
            detail_text: Some("Choose another place · Esc to cancel".to_string()),
        }),
    };
    let find_shown_placement_presentation = |screen: &Screen<TestBackend>| {
        screen
            .shown_viewer_paint
            .as_ref()
            .and_then(|viewer_paint| viewer_paint.placement_presentation.clone())
    };

    screen.refresh_at(&mut client, Some(active_tab_id), started_at);
    assert_eq!(
        screen.shown_placement_display,
        Some(expected_placement_display.clone()),
        "a refused target draws the tab as it is"
    );
    assert_eq!(
        find_shown_placement_presentation(&screen),
        Some(expected_placement_presentation.clone())
    );

    // A new frame that carries the same preview keeps the refused target.
    let mut next_render_snapshot = screen
        .last_snapshot
        .clone()
        .expect("the first frame painted");
    next_render_snapshot.placement_preview = Some(Arc::clone(&refused_placement_preview));
    screen.pending_snapshot = Some(next_render_snapshot);
    screen.refresh_at(&mut client, Some(active_tab_id), started_at);
    assert_eq!(screen.pending_snapshot, None, "the new frame is painted");
    assert_eq!(
        screen.shown_placement_display,
        Some(expected_placement_display)
    );
    assert_eq!(
        find_shown_placement_presentation(&screen),
        Some(expected_placement_presentation)
    );
}

#[test]
fn a_new_preview_animation_starts_from_the_last_visible_layout() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let initial_render_snapshot = screen.last_snapshot.clone().expect("initial frame");
    let source_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let placement_preview =
        hold_same_tab_placement_preview(&mut client, &initial_render_snapshot, source_pane_id);
    let base_tab_snapshot = get_displayed_tab_snapshot(&placement_preview).clone();
    let mut shown_tab_snapshot = base_tab_snapshot.clone();
    shown_tab_snapshot.tab_snapshot.layout_area.pane_slots[0]
        .outer_rect
        .origin
        .column = 12;
    // The content stands one cell inside the moved box.
    shown_tab_snapshot.tab_snapshot.layout_area.pane_slots[0]
        .content_rect
        .as_mut()
        .expect("the first pane shows content")
        .origin
        .column = 13;
    screen.shown_tab_snapshot = Some(shown_tab_snapshot.tab_snapshot.clone());

    let displayed_layout = screen.update_layout_animation(&mut client, started_at);

    assert_eq!(
        displayed_layout,
        (
            Some(PlacementDisplay {
                placement_preview,
                displayed_tab_snapshot: shown_tab_snapshot.tab_snapshot.clone(),
            }),
            None
        )
    );
    assert_eq!(
        screen.layout_animation,
        Some(LayoutAnimation {
            from_tab_snapshot: shown_tab_snapshot.tab_snapshot,
            to_tab_snapshot: base_tab_snapshot.tab_snapshot,
            raised_pane_ids: vec![source_pane_id],
            started_at,
        })
    );
}

#[test]
fn a_preview_of_the_tab_a_slide_reaches_keeps_the_slide() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, _, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let source_pane_id = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .pane_id;
    screen.pending_snapshot = Some(committed_snapshot.clone());
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");
    hold_same_tab_placement_preview(&mut client, &committed_snapshot, source_pane_id);

    let halfway_time = started_at + Duration::from_millis(80);
    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the placement preview paints");

    assert_eq!(
        list_shown_pane_rects(&screen)[0].0.origin,
        Point { column: 36, row: 0 },
        "the preview draws the slide 80 ms in"
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        Some(FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND)
    );
}

#[test]
fn a_session_frame_with_no_preview_drops_the_placement_preview_before_painting() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let initial_render_snapshot = screen.last_snapshot.clone().expect("the initial frame");
    let committed_tab_snapshot = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();
    let source_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    hold_same_tab_placement_preview(&mut client, &initial_render_snapshot, source_pane_id);
    screen
        .refresh_at(&mut client, Some(active_tab_id), started_at)
        .expect("the placement preview paints");
    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&initial_tab_snapshot)
    );

    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");

    assert_eq!(client.find_held_placement_preview(), None);
    assert_eq!(screen.shown_placement_display, None);
    assert_eq!(
        screen.layout_animation,
        Some(LayoutAnimation {
            from_tab_snapshot: initial_tab_snapshot,
            to_tab_snapshot: committed_tab_snapshot,
            raised_pane_ids: vec![source_pane_id],
            started_at,
        }),
        "the panes slide from the preview to the committed tab"
    );
}

#[test]
fn a_screen_preview_the_client_no_longer_holds_is_dropped_at_the_next_refresh() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let initial_snapshot = screen
        .last_snapshot
        .clone()
        .expect("the first frame is shown");
    let placement_preview = hold_same_tab_placement_preview(
        &mut client,
        &initial_snapshot,
        initial_tab_snapshot.layout_area.pane_slots[0].pane_id,
    );
    client.cancel_placement_mode();
    screen.shown_placement_display = Some(PlacementDisplay {
        placement_preview,
        displayed_tab_snapshot: initial_tab_snapshot,
    });
    assert_eq!(client.get_placement_snapshot(), None);

    screen.refresh_at(&mut client, Some(active_tab_id), started_at);

    assert_eq!(screen.shown_placement_display, None);
}

#[test]
fn a_frame_with_no_preview_slides_from_the_preview_to_its_tab_while_the_placement_waits() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let initial_snapshot = screen
        .last_snapshot
        .clone()
        .expect("the first frame is shown");
    let source_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let target_pane_id = initial_tab_snapshot.layout_area.pane_slots[1].pane_id;
    hold_same_tab_placement_preview(&mut client, &initial_snapshot, source_pane_id);
    let placement_mode = client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on");
    placement_mode.placement_target = Some(TiledPlacementTarget::Swap { target_pane_id });
    placement_mode.pending_placement_command_id = Some(CommandId::new());
    screen
        .refresh_at(&mut client, Some(active_tab_id), started_at)
        .expect("the swap target paints");
    let frame_time = started_at + SLIDE_DURATION;
    screen
        .refresh_at(&mut client, Some(active_tab_id), frame_time)
        .expect("the swap target settles");

    screen.pending_snapshot = Some(initial_snapshot);
    screen
        .commit_pending_snapshot(&mut client, frame_time)
        .expect("the frame with no preview paints");

    assert!(client.is_placement_confirmation_pending());
    assert_eq!(client.find_held_placement_preview(), None);
    assert_eq!(
        screen.layout_animation.as_ref().map(|layout_animation| (
            &layout_animation.to_tab_snapshot,
            layout_animation.started_at
        )),
        Some((&initial_tab_snapshot, frame_time)),
        "the panes slide to the frame's tab"
    );

    let settled_time = frame_time + SLIDE_DURATION;
    screen
        .refresh_at(&mut client, Some(active_tab_id), settled_time)
        .expect("the frame without the preview paints");

    assert_eq!(screen.shown_placement_display, None);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            settled_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&initial_tab_snapshot)
    );
}

/// Paint the swapped-pane frames with a placement notice between them, after
/// `apply_tab_change` edits the committed frame's tab, and assert that the
/// committed tab draws at once with no slide scheduled.
fn assert_committed_tab_change_starts_no_slide(
    tab_change_name: &str,
    apply_tab_change: fn(&mut TabSnapshot),
) {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, _, mut committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    apply_tab_change(&mut committed_snapshot.session_snapshot.active_tab_snapshot);
    let committed_tab_snapshot = committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .clone();

    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");

    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&committed_tab_snapshot),
        "a committed frame with a changed {tab_change_name} draws at once"
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None,
        "a committed frame with a changed {tab_change_name} schedules no slide"
    );
}

#[test]
fn a_committed_frame_with_another_tab_size_layout_mode_or_no_room_starts_no_slide() {
    assert_committed_tab_change_starts_no_slide("tab size", |tab_snapshot| {
        tab_snapshot.layout_area.solved_size = Size {
            column_count: 79,
            row_count: 24,
        };
    });
    assert_committed_tab_change_starts_no_slide("layout mode", |tab_snapshot| {
        tab_snapshot.layout_area.layout_mode = LayoutMode::Fullscreen {
            focused_pane_id: tab_snapshot.layout_area.pane_slots[0].pane_id,
        };
    });
    assert_committed_tab_change_starts_no_slide("every pane suppressed", |tab_snapshot| {
        tab_snapshot.layout_area.is_every_pane_suppressed = true;
    });
}

/// How a test ends the pane placement mode or keeps it after a confirmation.
const CONFIRMING_MODES: [(PlacementModeLifetime, bool); 3] = [
    (PlacementModeLifetime::UntilDragEnds, false),
    (PlacementModeLifetime::UntilCancelled, false),
    (PlacementModeLifetime::UntilCancelled, true),
];

/// How far each pane `screen` drew last is from its slot in `end_tab_snapshot`:
/// the columns and rows between the two outer rects, added up, in slot order of
/// `end_tab_snapshot`. A pane that is not drawn is left out.
fn list_pane_distances(screen: &Screen<TestBackend>, end_tab_snapshot: &TabSnapshot) -> Vec<u32> {
    let shown_tab_snapshot = screen
        .shown_tab_snapshot
        .as_ref()
        .expect("the screen drew a tab");
    end_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .filter_map(|end_pane_slot| {
            let shown_rect = shown_tab_snapshot
                .layout_area
                .pane_slots
                .iter()
                .find(|pane_slot| pane_slot.pane_id == end_pane_slot.pane_id)?
                .outer_rect;
            let end_rect = end_pane_slot.outer_rect;
            Some(
                [
                    (shown_rect.origin.column, end_rect.origin.column),
                    (shown_rect.origin.row, end_rect.origin.row),
                    (shown_rect.size.column_count, end_rect.size.column_count),
                    (shown_rect.size.row_count, end_rect.size.row_count),
                ]
                .map(|(shown, end)| u32::from(shown.abs_diff(end)))
                .iter()
                .sum(),
            )
        })
        .collect()
}

/// Put `client` in pane placement mode on the drawn swapped-pane frame, select
/// `placement_target` for the left pane, draw the preview at `started_at`, and
/// record a pending confirmation. Returns the confirmed frame, which shows the
/// preview's placed tab, and that tab.
fn confirm_placement_from_preview(
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    (lifetime, should_stay): (PlacementModeLifetime, bool),
    build_placement_target: impl Fn(TabId, PaneId) -> TiledPlacementTarget,
    started_at: Instant,
) -> (RenderSnapshot, TabSnapshot) {
    client
        .client_config
        .should_stay_in_pane_placement_mode_after_placement = should_stay;
    let (active_tab_id, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(client, screen, started_at);
    let initial_snapshot = screen.last_snapshot.clone().expect("the first frame");
    let source_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let target_pane_id = initial_tab_snapshot.layout_area.pane_slots[1].pane_id;
    let placement_preview =
        hold_same_tab_placement_preview(client, &initial_snapshot, source_pane_id);
    client.placement_state.placement_mode_lifetime = lifetime;
    let placement_target = build_placement_target(active_tab_id, target_pane_id);
    let command_id = CommandId::new();
    let placement_mode = client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on");
    placement_mode.placement_target = Some(placement_target.clone());
    screen
        .refresh_at(client, Some(active_tab_id), started_at)
        .expect("the target paints");
    let placed_tab_snapshot = placement_preview
        .find_placement_snapshot()
        .and_then(|placement_snapshot| {
            placement_snapshot
                .build_placed_preview(&placement_target)
                .ok()
        })
        .expect("the tab takes the placement")
        .placed_tab_snapshot
        .tab_snapshot;
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .pending_placement_command_id = Some(command_id);

    let mut confirmed_snapshot = initial_snapshot;
    confirmed_snapshot.session_snapshot.active_tab_snapshot = TabSnapshot {
        last_pane_placement: Some(build_last_pane_placement(command_id)),
        ..placed_tab_snapshot.clone()
    };
    confirmed_snapshot
        .client_snapshot
        .last_applied_placement_command_id = Some(command_id);
    confirmed_snapshot.placement_preview = should_stay.then(|| {
        let mut confirmed_client = build_test_client();
        hold_same_tab_placement_preview(&mut confirmed_client, &confirmed_snapshot, source_pane_id)
    });
    (confirmed_snapshot, placed_tab_snapshot)
}

#[test]
fn a_confirmed_placement_draws_no_frame_with_a_pane_farther_from_its_new_place() {
    let placement_targets: [fn(TabId, PaneId) -> TiledPlacementTarget; 3] = [
        |_, target_pane_id| TiledPlacementTarget::Swap { target_pane_id },
        |destination_tab_id, target_pane_id| TiledPlacementTarget::Split {
            destination_tab_id,
            anchor: PanePlacementAnchor::Pane(target_pane_id),
            direction: Direction::Down,
        },
        |_, target_pane_id| TiledPlacementTarget::Stack { target_pane_id },
    ];
    // Before the preview's slide ends, and 400 ms after the confirmation.
    let answer_delays = [Duration::from_millis(40), Duration::from_millis(400)];

    for confirming_mode in CONFIRMING_MODES {
        for build_placement_target in placement_targets {
            for (answer_delay, is_reconnected) in answer_delays
                .into_iter()
                .flat_map(|answer_delay| [(answer_delay, false), (answer_delay, true)])
            {
                let mut client = build_test_client();
                let mut screen = build_test_screen();
                let started_at = Instant::now();
                let (confirmed_snapshot, placed_tab_snapshot) = confirm_placement_from_preview(
                    &mut client,
                    &mut screen,
                    confirming_mode,
                    build_placement_target,
                    started_at,
                );
                let active_tab_id = placed_tab_snapshot.tab_id;
                let mut distances = vec![list_pane_distances(&screen, &placed_tab_snapshot)];

                let frame_time = started_at + answer_delay;
                screen.refresh_at(&mut client, Some(active_tab_id), frame_time);
                distances.push(list_pane_distances(&screen, &placed_tab_snapshot));
                if is_reconnected {
                    screen.reset_connection();
                }
                screen.pending_snapshot = Some(confirmed_snapshot);
                screen
                    .commit_pending_snapshot(&mut client, frame_time)
                    .expect("the confirmed frame paints");
                distances.push(list_pane_distances(&screen, &placed_tab_snapshot));
                for elapsed_ms in [20, 60, 100, 160, 200] {
                    screen.refresh_at(
                        &mut client,
                        Some(active_tab_id),
                        frame_time + Duration::from_millis(elapsed_ms),
                    );
                    distances.push(list_pane_distances(&screen, &placed_tab_snapshot));
                }

                for drawn_pair in distances.windows(2) {
                    assert!(
                        drawn_pair[1]
                            .iter()
                            .zip(&drawn_pair[0])
                            .all(|(next_distance, previous_distance)| next_distance <= previous_distance),
                        "{confirming_mode:?} after {answer_delay:?}, reconnected {is_reconnected}: {distances:?}"
                    );
                }
                assert_eq!(
                    distances
                        .last()
                        .map(|pane_distances| pane_distances.iter().sum()),
                    Some(0_u32),
                    "{confirming_mode:?} after {answer_delay:?}, reconnected {is_reconnected}"
                );
            }
        }
    }
}

#[test]
fn a_confirmed_placement_another_person_changed_slides_from_the_screen_to_the_new_tab() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (mut confirmed_snapshot, placed_tab_snapshot) = confirm_placement_from_preview(
        &mut client,
        &mut screen,
        CONFIRMING_MODES[1],
        |_, target_pane_id| TiledPlacementTarget::Swap { target_pane_id },
        started_at,
    );
    let active_tab_id = placed_tab_snapshot.tab_id;
    // The preview swapped the moved pane into the second slot.
    let source_pane_id = placed_tab_snapshot.layout_area.pane_slots[1].pane_id;
    let frame_time = started_at + SLIDE_DURATION;
    screen.refresh_at(&mut client, Some(active_tab_id), frame_time);
    // Another person moves the panes back before the confirmed frame arrives.
    let tab_snapshot = &mut confirmed_snapshot.session_snapshot.active_tab_snapshot;
    let first_rect = tab_snapshot.layout_area.pane_slots[0].outer_rect;
    let second_rect = tab_snapshot.layout_area.pane_slots[1].outer_rect;
    tab_snapshot.layout_area.pane_slots[0].outer_rect = second_rect;
    tab_snapshot.layout_area.pane_slots[1].outer_rect = first_rect;
    tab_snapshot.last_pane_placement = Some(build_last_pane_placement(CommandId::new()));
    let changed_tab_snapshot = tab_snapshot.clone();

    screen.pending_snapshot = Some(confirmed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, frame_time)
        .expect("the confirmed frame paints");

    assert_eq!(
        screen.layout_animation,
        Some(LayoutAnimation {
            from_tab_snapshot: placed_tab_snapshot,
            to_tab_snapshot: changed_tab_snapshot,
            raised_pane_ids: vec![source_pane_id],
            started_at: frame_time,
        })
    );
}

#[test]
fn a_refused_or_cancelled_placement_slides_back_to_the_frames_tab() {
    for is_refused in [true, false] {
        let mut client = build_test_client();
        let mut screen = build_test_screen();
        let started_at = Instant::now();
        let (_, placed_tab_snapshot) = confirm_placement_from_preview(
            &mut client,
            &mut screen,
            CONFIRMING_MODES[1],
            |_, target_pane_id| TiledPlacementTarget::Swap { target_pane_id },
            started_at,
        );
        let active_tab_id = placed_tab_snapshot.tab_id;
        // The preview swapped the moved pane into the second slot.
        let source_pane_id = placed_tab_snapshot.layout_area.pane_slots[1].pane_id;
        let frame_tab_snapshot = screen
            .last_snapshot
            .as_ref()
            .expect("the first frame")
            .session_snapshot
            .active_tab_snapshot
            .clone();
        let settled_time = started_at + SLIDE_DURATION;
        screen.refresh_at(&mut client, Some(active_tab_id), settled_time);

        let command_id = client
            .placement_state
            .placement_mode
            .as_ref()
            .and_then(|placement_mode| placement_mode.pending_placement_command_id)
            .expect("a confirmation waits");
        if is_refused {
            client.reject_sent_command(command_id);
        } else {
            client.cancel_placement_mode();
            client.clear_placement_draft();
            client.cancel_placement_mode();
        }
        screen.refresh_at(&mut client, Some(active_tab_id), settled_time);

        assert_eq!(
            screen.layout_animation,
            Some(LayoutAnimation {
                from_tab_snapshot: placed_tab_snapshot,
                to_tab_snapshot: frame_tab_snapshot,
                raised_pane_ids: vec![source_pane_id],
                started_at: settled_time,
            }),
            "is_refused: {is_refused}"
        );
    }
}

#[test]
fn a_confirmed_dock_moves_no_pane() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, target_pane_id, placement_preview) =
        select_floating_placement_source(&mut client, &mut screen, started_at);
    let placement_target = TiledPlacementTarget::Split {
        destination_tab_id: active_tab_id,
        anchor: PanePlacementAnchor::Pane(target_pane_id),
        direction: Direction::Right,
    };
    let placed_tab_snapshot = placement_preview
        .find_placement_snapshot()
        .and_then(|placement_snapshot| {
            placement_snapshot
                .build_placed_preview(&placement_target)
                .ok()
        })
        .expect("the tab takes the floating pane")
        .placed_tab_snapshot
        .tab_snapshot;

    assert_confirmed_frame_moves_no_pane(
        &mut client,
        &mut screen,
        placement_target,
        placed_tab_snapshot,
        started_at,
    );
}

#[test]
fn a_confirmed_move_to_another_tab_moves_no_pane() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let initial_snapshot = screen.last_snapshot.clone().expect("the first frame");
    let source_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let mut destination_tab_snapshot = initial_tab_snapshot.clone();
    destination_tab_snapshot.tab_id = TabId::new();
    destination_tab_snapshot.layout_area.pane_slots[0].pane_id = PaneId::new();
    destination_tab_snapshot.layout_area.pane_slots[1].pane_id = PaneId::new();
    let destination_tab_id = destination_tab_snapshot.tab_id;
    let target_pane_id = destination_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let placement_preview = Arc::new(PlacementPreview::Available(Box::new(PlacementSnapshot {
        source_pane_id,
        source: PlacementSource::Tiled(Box::new(build_frame_placement_tab_snapshot(
            initial_tab_snapshot,
        ))),
        destination_tab_id,
        destination_tab_snapshot: Some(build_frame_placement_tab_snapshot(
            destination_tab_snapshot.clone(),
        )),
        pane_sizing: koshi_layout::solver::PaneSizing::default(),
        insertion_tab_sizes: koshi_layout::placement::PlacementTabSizes {
            destination_tab_size: Some(
                initial_snapshot
                    .session_snapshot
                    .active_tab_snapshot
                    .layout_area
                    .solved_size,
            ),
            source_tab_size: None,
        },
        swap_tab_sizes: Vec::new(),
    })));
    client.placement_state.placement_preview = Some(Arc::clone(&placement_preview));
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilDragEnds;
    let placement_target = TiledPlacementTarget::Split {
        destination_tab_id,
        anchor: PanePlacementAnchor::Pane(target_pane_id),
        direction: Direction::Right,
    };
    let placed_tab_snapshot = placement_preview
        .find_placement_snapshot()
        .and_then(|placement_snapshot| {
            placement_snapshot
                .build_placed_preview(&placement_target)
                .ok()
        })
        .expect("the other tab takes the pane")
        .placed_tab_snapshot
        .tab_snapshot;

    assert_confirmed_frame_moves_no_pane(
        &mut client,
        &mut screen,
        placement_target,
        placed_tab_snapshot,
        started_at,
    );
}

/// Select `placement_target` in the pane placement mode `client` is in, draw
/// its preview until the preview's slide ends, and confirm it. Then draw the
/// confirmed frame, whose active tab is `placed_tab_snapshot`, and assert that
/// it draws that tab with no slide.
fn assert_confirmed_frame_moves_no_pane(
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    placement_target: TiledPlacementTarget,
    placed_tab_snapshot: TabSnapshot,
    started_at: Instant,
) {
    let initial_snapshot = screen.last_snapshot.clone().expect("the first frame");
    let active_tab_id = initial_snapshot.client_snapshot.active_tab_id;
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .placement_target = Some(placement_target);
    screen.refresh_at(client, Some(active_tab_id), started_at);
    let settled_time = started_at + SLIDE_DURATION;
    screen.refresh_at(client, Some(active_tab_id), settled_time);
    assert_eq!(
        screen.shown_tab_snapshot.as_ref(),
        Some(&placed_tab_snapshot)
    );

    let command_id = CommandId::new();
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .pending_placement_command_id = Some(command_id);
    let confirmed_tab_snapshot = TabSnapshot {
        last_pane_placement: Some(build_last_pane_placement(command_id)),
        ..placed_tab_snapshot
    };
    let mut confirmed_snapshot = initial_snapshot;
    confirmed_snapshot.client_snapshot.active_tab_id = confirmed_tab_snapshot.tab_id;
    confirmed_snapshot
        .client_snapshot
        .last_applied_placement_command_id = Some(command_id);
    confirmed_snapshot.session_snapshot.active_tab_snapshot = confirmed_tab_snapshot.clone();
    screen.pending_snapshot = Some(confirmed_snapshot);
    screen
        .commit_pending_snapshot(client, settled_time)
        .expect("the confirmed frame paints");

    assert_eq!(screen.layout_animation, None);
    assert_eq!(screen.shown_tab_snapshot, Some(confirmed_tab_snapshot));
}

#[test]
fn a_frame_whose_tab_names_no_placement_starts_no_slide_from_a_tab_that_named_one() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, initial_tab_snapshot, mut committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    screen.shown_tab_snapshot = Some(TabSnapshot {
        last_pane_placement: Some(build_last_pane_placement(CommandId::new())),
        ..initial_tab_snapshot
    });
    committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = None;
    screen.pending_snapshot = Some(committed_snapshot);

    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the frame paints");

    assert_eq!(screen.layout_animation, None);
}

#[test]
fn a_tab_renamed_during_a_slide_draws_the_new_name_and_keeps_the_slide() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, _, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let mut renamed_snapshot = committed_snapshot.clone();
    renamed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .tab_name = "logs".to_string();
    screen.pending_snapshot = Some(committed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the committed frame paints");

    screen.pending_snapshot = Some(renamed_snapshot);
    screen
        .commit_pending_snapshot(&mut client, started_at + Duration::from_millis(80))
        .expect("the renamed frame paints");

    assert_eq!(
        screen
            .shown_tab_snapshot
            .as_ref()
            .map(|tab_snapshot| tab_snapshot.tab_name.as_str()),
        Some("logs")
    );
    assert_eq!(
        list_shown_pane_rects(&screen)[0].0.origin,
        Point { column: 36, row: 0 },
        "80 ms into the slide that began with the first committed frame"
    );
}

#[test]
fn a_preview_of_a_zoomed_tab_slides_from_the_preview_tab() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, _) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let initial_snapshot = screen.last_snapshot.clone().expect("the first frame");
    let source_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    let target_pane_id = initial_tab_snapshot.layout_area.pane_slots[1].pane_id;
    screen.shown_tab_snapshot = Some(TabSnapshot {
        layout_area: LayoutAreaSnapshot {
            layout_mode: LayoutMode::Fullscreen {
                focused_pane_id: source_pane_id,
            },
            ..initial_tab_snapshot.layout_area.clone()
        },
        ..initial_tab_snapshot.clone()
    });
    hold_same_tab_placement_preview(&mut client, &initial_snapshot, source_pane_id);
    client
        .placement_state
        .placement_mode
        .as_mut()
        .expect("pane placement mode is on")
        .placement_target = Some(TiledPlacementTarget::Swap { target_pane_id });

    screen.refresh_at(&mut client, Some(active_tab_id), started_at);

    assert_eq!(
        screen
            .layout_animation
            .as_ref()
            .map(|layout_animation| &layout_animation.from_tab_snapshot),
        Some(&initial_tab_snapshot)
    );
}

#[test]
fn an_attach_request_carries_the_link_timeout_it_is_given() {
    for link_timeout_ms in [None, Some(30_000)] {
        let attach_request = build_attach_prepare_request(
            None,
            None,
            TEXT_ONLY_ATTACH_SETTINGS,
            None,
            link_timeout_ms,
            None,
            None,
            false,
            ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        );
        let IpcRequestKind::Attach {
            link_timeout_ms: sent_link_timeout_ms,
            ..
        } = take_prepared_attach(attach_request)
        else {
            panic!("expected an attach request");
        };
        assert_eq!(sent_link_timeout_ms, link_timeout_ms);
    }
}

/// The frame that moves a viewer to a session that does not run.
fn build_switch_to_no_session() -> Incoming {
    build_session_event_incoming(SessionEvent::SwitchTo {
        target: koshi_core::command::SwitchTarget::Session {
            session_id: SessionId::new(),
            owner_user_id: None,
            session_name: None,
        },
        pane_id: None,
    })
}

#[test]
fn a_detach_while_a_move_runs_ends_the_attachment() {
    let (attachment_ending, _) = run_attachment_until_the_terminal_goes(
        build_local_home(),
        30_000,
        vec![
            build_switch_to_no_session(),
            build_session_event_incoming(SessionEvent::Detached),
        ],
        Duration::ZERO,
    );

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
}

#[test]
fn a_session_that_ends_while_a_move_fails_ends_the_attachment_after_the_move() {
    let (incoming_sender, _request_receiver, attachment_ending_receiver) = start_test_attachment(
        build_local_home(),
        30_000,
        vec![
            build_switch_to_no_session(),
            build_session_event_incoming(SessionEvent::Quit),
        ],
    );

    // No other event reaches the loop: the report of the failed move ends it.
    let attachment_ending = attachment_ending_receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the attachment ended");
    drop(incoming_sender);

    assert_eq!(attachment_ending, AttachmentEnding::SessionEnded);
}

/// Run one attachment in `home` with `remote_link_timeout_ms`, with
/// `first_incoming_events` queued before it starts, then after
/// `terminal_gone_delay` tell it this terminal went away. Returns how it ended
/// and every request it queued.
fn run_attachment_until_the_terminal_goes(
    home: Home,
    remote_link_timeout_ms: u32,
    first_incoming_events: Vec<Incoming>,
    terminal_gone_delay: Duration,
) -> (AttachmentEnding, Vec<IpcRequestKind>) {
    let (incoming_sender, request_receiver, attachment_ending_receiver) =
        start_test_attachment(home, remote_link_timeout_ms, first_incoming_events);
    thread::sleep(terminal_gone_delay);
    let _ = incoming_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let attachment_ending = attachment_ending_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the attachment ended");
    let sent_request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .collect();
    (attachment_ending, sent_request_kinds)
}

/// Start one attachment in `home` with `remote_link_timeout_ms` on its own
/// thread, with `first_incoming_events` queued in the loop's channel before
/// it starts. Returns the sender into the loop's channel, the receiver of
/// every request the loop queues, and the receiver of how the attachment
/// ended.
fn start_test_attachment(
    home: Home,
    remote_link_timeout_ms: u32,
    first_incoming_events: Vec<Incoming>,
) -> (
    mpsc::SyncSender<Incoming>,
    mpsc::Receiver<IpcRequest>,
    mpsc::Receiver<AttachmentEnding>,
) {
    start_test_attachment_on_link(home, remote_link_timeout_ms, first_incoming_events, None)
}

/// [`start_test_attachment`] on a link that `link_check` checks.
fn start_test_attachment_on_link(
    home: Home,
    remote_link_timeout_ms: u32,
    first_incoming_events: Vec<Incoming>,
    link_check: Option<LinkCheck>,
) -> (
    mpsc::SyncSender<Incoming>,
    mpsc::Receiver<IpcRequest>,
    mpsc::Receiver<AttachmentEnding>,
) {
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    for incoming_event in first_incoming_events {
        incoming_sender
            .send(incoming_event)
            .expect("the loop's channel takes it");
    }
    let loop_incoming_sender = incoming_sender.clone();
    let (request_sender, request_receiver) = mpsc::channel();
    let (attachment_ending_sender, attachment_ending_receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut client = build_test_client();
        let client_id = client.get_client_id();
        let mut screen = build_test_screen();
        let mut uplink = build_test_uplink(request_sender);
        uplink.remote_link_timeout_ms = remote_link_timeout_ms;
        uplink.link_check = link_check;
        uplink.local_echo = LocalEcho::new(
            matches!(home, Home::Remote { .. }),
            client.get_client_config().local_echo,
        );
        let mut cell_size_query =
            terminal::CellSizeQuery::from_current_measurement(None, false, false);
        let attachment_ending = run_attachment(
            &home,
            SessionId::new(),
            client_id,
            ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
            None,
            &mut client,
            &mut screen,
            &mut uplink,
            TEXT_ONLY_ATTACH_SETTINGS,
            &mut cell_size_query,
            &mut Vec::new(),
            loop_incoming_sender,
            incoming_receiver,
            None,
        );
        let _ = attachment_ending_sender.send(attachment_ending);
    });
    (
        incoming_sender,
        request_receiver,
        attachment_ending_receiver,
    )
}

/// The event of a `koshi.kdl` that sets `local-echo` to `local_echo_mode`.
pub(super) fn build_local_echo_config_change(local_echo_mode: LocalEchoMode) -> Incoming {
    Incoming::ConfigFilesRead(Box::new(viewer_config_watch::ConfigFilesRead {
        viewer_config_reading: crate::tests::build_viewer_config_reading(
            Some(PartialKoshiConfig {
                local_echo: Some(local_echo_mode),
                ..PartialKoshiConfig::default()
            }),
            None,
            None,
        ),
        new_config_warnings: Vec::new(),
    }))
}

/// `koshi.kdl` changes `local-echo` to `always`, a key is typed, `koshi.kdl`
/// changes it to `never`, and a key is typed, all in one pass of the loop.
#[test]
fn a_local_echo_change_applies_before_the_next_key_of_the_same_pass() {
    let build_key_press = |character| {
        build_input_incoming(
            RuntimeEvent::KeyInput {
                client_id: ClientId::new(),
                key_input: crate::tests::build_key_input_for_chord(build_plain_chord(character)),
            },
            Instant::now(),
        )
    };

    let (_, sent_request_kinds) = run_attachment_until_the_terminal_goes(
        build_remote_home(),
        60_000,
        vec![
            build_local_echo_config_change(LocalEchoMode::Always),
            build_key_press('a'),
            build_local_echo_config_change(LocalEchoMode::Never),
            build_key_press('b'),
        ],
        Duration::ZERO,
    );

    let input_sequences: Vec<Option<NonZeroU64>> = sent_request_kinds
        .into_iter()
        .filter_map(|request_kind| match request_kind {
            IpcRequestKind::Keyboard { key_inputs, .. } => Some(key_inputs),
            _ => None,
        })
        .flatten()
        .map(|key_input| key_input.input_sequence)
        .collect();
    assert_eq!(input_sequences, vec![NonZeroU64::new(1), None]);
}

/// The check of a link that leaves from `local_ip_address` and reads nothing.
fn build_silent_link_check(local_ip_address: std::net::IpAddr) -> LinkCheck {
    let (_session_connection, reader, _writer) = build_test_event_stream();
    LinkCheck::start(reader, SocketAddr::new(local_ip_address, 40000)).1
}

/// Run a remote attachment whose first event is a change of the network, on a
/// link that leaves from `local_ip_address` and gives no answer. The dial after
/// it finds no saved server, which ends the attachment. Returns how long that
/// took and every request the link got.
fn run_silent_link_after_network_change(
    local_ip_address: std::net::IpAddr,
) -> (Duration, Vec<IpcRequestKind>) {
    let started_at = Instant::now();
    let (_incoming_sender, request_receiver, attachment_ending_receiver) =
        start_test_attachment_on_link(
            build_remote_home(),
            60_000,
            vec![Incoming::NetworkChanged],
            Some(build_silent_link_check(local_ip_address)),
        );
    let attachment_ending = attachment_ending_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the attachment ended");
    let ended_after = started_at.elapsed();
    assert!(
        matches!(attachment_ending, AttachmentEnding::LinkLost(_)),
        "{attachment_ending:?}"
    );
    let sent_request_kinds = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .collect();
    (ended_after, sent_request_kinds)
}

#[test]
fn a_silent_link_after_a_network_change_is_left_after_2_seconds_and_dialled_at_once() {
    let (ended_after, sent_request_kinds) =
        run_silent_link_after_network_change(TEST_LOCAL_ADDRESS.ip());

    assert_eq!(
        sent_request_kinds,
        vec![
            IpcRequestKind::MeasureRoundTrip,
            IpcRequestKind::Ping,
            IpcRequestKind::Leaving { is_returning: true },
        ]
    );
    assert!(
        ended_after >= Duration::from_secs(2) && ended_after < Duration::from_secs(3),
        "{ended_after:?}"
    );
}

#[test]
fn a_link_from_an_address_this_machine_lost_is_left_and_dialled_at_once() {
    // TEST-NET-1 of RFC 5737, which no machine holds.
    let absent_address = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));

    let (ended_after, sent_request_kinds) = run_silent_link_after_network_change(absent_address);

    assert_eq!(
        sent_request_kinds,
        vec![IpcRequestKind::Leaving { is_returning: true }]
    );
    assert!(ended_after < Duration::from_secs(1), "{ended_after:?}");
}

#[test]
fn a_link_that_answers_after_a_network_change_is_kept() {
    let (incoming_sender, request_receiver, attachment_ending_receiver) =
        start_test_attachment_on_link(
            build_remote_home(),
            60_000,
            vec![Incoming::NetworkChanged],
            Some(build_silent_link_check(TEST_LOCAL_ADDRESS.ip())),
        );
    let check_request = request_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the check goes out");
    assert_eq!(check_request.request_kind, IpcRequestKind::MeasureRoundTrip);
    incoming_sender
        .send(Incoming::Frame {
            connection_index: INITIAL_CONNECTION_INDEX,
            session_event_result: Ok(SessionEvent::RoundTripAnswer {
                request_id: check_request.request_id,
                session_uptime: None,
            }),
        })
        .expect("the loop's channel takes it");

    assert_eq!(
        attachment_ending_receiver.recv_timeout(Duration::from_millis(2500)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the link stands past the time a silent one has"
    );
    let _ = incoming_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    assert_eq!(
        attachment_ending_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(AttachmentEnding::TerminalGone)
    );
}

#[test]
fn a_remote_link_sends_its_first_ping_as_soon_as_the_attachment_starts() {
    // A 60-second link timeout pings every 20 seconds after the first ping.
    let (incoming_sender, request_receiver, attachment_ending_receiver) =
        start_test_attachment(build_remote_home(), 60_000, Vec::new());

    let first_request = request_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the loop queues a request inside 10 seconds");
    let _ = incoming_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let attachment_ending = attachment_ending_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the attachment ended");

    assert_eq!(
        first_request,
        IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::MeasureRoundTrip,
        }
    );
    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    let later_request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .collect();
    assert_eq!(
        later_request_kinds,
        vec![IpcRequestKind::Leaving {
            is_returning: false
        }]
    );
}

#[test]
fn a_remote_link_pings_on_its_cadence_and_its_last_request_says_the_viewer_does_not_return() {
    let (attachment_ending, sent_request_kinds) = run_attachment_until_the_terminal_goes(
        build_remote_home(),
        30,
        Vec::new(),
        Duration::from_millis(300),
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    let (last_request_kind, earlier_request_kinds) = sent_request_kinds
        .split_last()
        .expect("the loop queued requests");
    assert_eq!(
        *last_request_kind,
        IpcRequestKind::Leaving {
            is_returning: false
        }
    );
    let (first_request_kind, later_request_kinds) = earlier_request_kinds
        .split_first()
        .expect("the first pass sends a heartbeat");
    assert_eq!(*first_request_kind, IpcRequestKind::MeasureRoundTrip);
    assert!(
        !later_request_kinds.is_empty(),
        "a 10 ms cadence pings again within 300 ms"
    );
    assert!(
        later_request_kinds
            .iter()
            .all(|request_kind| *request_kind == IpcRequestKind::Ping),
        "every heartbeat that waits for a round trip answer is a ping, got {later_request_kinds:?}"
    );
}

#[test]
fn a_slow_round_trip_answer_numbers_the_keys_that_follow_it() {
    let (incoming_sender, request_receiver, attachment_ending_receiver) =
        start_test_attachment(build_remote_home(), 60_000, Vec::new());
    let receive_request = || {
        request_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the loop queues a request inside 10 seconds")
    };
    let build_key_request_kind = |input_sequence| IpcRequestKind::Keyboard {
        key_inputs: vec![KeyInput {
            input_sequence,
            ..build_key_inputs_for_text("a")[0].clone()
        }],
        painted_input_pane_moved_by_others_count: 0,
    };
    let send_key = || {
        incoming_sender
            .send(build_input_incoming(
                RuntimeEvent::KeyInput {
                    client_id: ClientId::new(),
                    key_input: build_key_inputs_for_text("a")[0].clone(),
                },
                Instant::now(),
            ))
            .expect("the loop's channel takes it");
    };
    let round_trip_request = receive_request();
    assert_eq!(
        round_trip_request.request_kind,
        IpcRequestKind::MeasureRoundTrip
    );
    send_key();
    assert_eq!(receive_request().request_kind, build_key_request_kind(None));

    thread::sleep(Duration::from_millis(40));
    incoming_sender
        .send(Incoming::Frame {
            connection_index: 0,
            session_event_result: Ok(SessionEvent::RoundTripAnswer {
                request_id: round_trip_request.request_id,
                session_uptime: None,
            }),
        })
        .expect("the loop's channel takes it");
    send_key();

    assert_eq!(
        receive_request().request_kind,
        build_key_request_kind(NonZeroU64::new(2))
    );
    let _ = incoming_sender.send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    assert_eq!(
        attachment_ending_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the attachment ended"),
        AttachmentEnding::TerminalGone
    );
}

#[test]
fn a_local_link_sends_no_ping() {
    let (attachment_ending, sent_request_kinds) = run_attachment_until_the_terminal_goes(
        build_local_home(),
        30,
        Vec::new(),
        Duration::from_millis(300),
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        sent_request_kinds,
        vec![IpcRequestKind::Leaving {
            is_returning: false
        }]
    );
}
#[test]
fn a_remote_viewer_leaving_a_dropped_link_to_dial_again_says_it_returns() {
    // Both events wait in the queue before the loop starts, so the loop reads
    // the dropped link before its first ping. The terminal goes away before
    // the first dial is due, so no dial runs.
    let (attachment_ending, sent_request_kinds) = run_attachment_until_the_terminal_goes(
        build_remote_home(),
        30_000,
        vec![
            Incoming::Frame {
                connection_index: INITIAL_CONNECTION_INDEX,
                session_event_result: Err(IpcError::Disconnected),
            },
            build_input_incoming(RuntimeEvent::Quit, Instant::now()),
        ],
        Duration::ZERO,
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        sent_request_kinds,
        vec![IpcRequestKind::Leaving { is_returning: true }],
        "the dropped link's queue is closed: no second Leaving follows"
    );
}

/// Set the action of each of `signals` to `signal_action`, `SIG_IGN` or
/// `SIG_DFL`.
#[cfg(unix)]
pub(crate) fn set_signal_actions(signals: &[libc::c_int], signal_action: libc::sighandler_t) {
    for &signal in signals {
        // SAFETY: `SIG_IGN` and `SIG_DFL` are valid actions for every
        // termination and stop signal, and the call installs no handler
        // function.
        unsafe { libc::signal(signal, signal_action) };
    }
}

/// Wait for the quit a termination signal puts on the input channel.
#[cfg(unix)]
fn receive_signal_quit(input_receiver: &mpsc::Receiver<TerminalInput>) {
    let terminal_input = input_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the signal reaches the input channel");
    let [RuntimeEvent::Quit] = terminal_input.runtime_events.as_slice() else {
        panic!("the channel contained another input event");
    };
}

#[cfg(unix)]
#[test]
fn a_termination_signal_ends_the_attachment_and_is_recorded_unless_this_process_ignores_it() {
    // This is the only test that starts a watch or raises a termination
    // signal: the signals' actions belong to the whole test process.
    let (input_sender, input_receiver) = mpsc::sync_channel(INCOMING_QUEUE_CAPACITY);
    let should_run_default_action = &TERMINATION_SIGNAL_ACTIONS.should_run_default_action;

    set_signal_actions(&TERMINATION_SIGNALS, libc::SIG_IGN);
    let watch_of_ignored_signals =
        TerminalCloseWatch::start_terminal_close_watch(input_sender.clone())
            .expect("the signal actions are read");
    assert!(
        watch_of_ignored_signals.is_none(),
        "a process that ignores every termination signal starts no watch"
    );

    set_signal_actions(&[libc::SIGTERM, libc::SIGINT, libc::SIGQUIT], libc::SIG_DFL);
    let watch_without_hangup = TerminalCloseWatch::start_terminal_close_watch(input_sender.clone())
        .expect("the termination signals are registered")
        .expect("a process that ignores only SIGHUP starts a watch");
    assert!(!should_run_default_action.load(Ordering::SeqCst));
    signal_hook::low_level::raise(libc::SIGHUP).expect("SIGHUP is raised");
    signal_hook::low_level::raise(libc::SIGTERM).expect("SIGTERM is raised");
    receive_signal_quit(&input_receiver);
    assert_eq!(
        take_received_termination_signal(),
        Some(libc::SIGTERM),
        "the ignored SIGHUP is neither watched nor recorded"
    );
    assert!(
        should_run_default_action.load(Ordering::SeqCst),
        "the next signal after a taken one runs its default action"
    );
    drop(watch_without_hangup);

    set_signal_actions(&[libc::SIGHUP], libc::SIG_DFL);
    let watch_of_every_signal =
        TerminalCloseWatch::start_terminal_close_watch(input_sender.clone())
            .expect("the termination signals are registered")
            .expect("a process that ignores no termination signal starts a watch");
    assert!(!should_run_default_action.load(Ordering::SeqCst));
    signal_hook::low_level::raise(libc::SIGHUP).expect("SIGHUP is raised");
    receive_signal_quit(&input_receiver);
    assert_eq!(take_received_termination_signal(), Some(libc::SIGHUP));
    assert_eq!(take_received_termination_signal(), None);
    drop(watch_of_every_signal);

    let watch_that_takes_no_signal = TerminalCloseWatch::start_terminal_close_watch(input_sender)
        .expect("the termination signals are registered")
        .expect("a process that ignores no termination signal starts a watch");
    assert!(!should_run_default_action.load(Ordering::SeqCst));
    drop(watch_that_takes_no_signal);
    assert!(
        should_run_default_action.load(Ordering::SeqCst),
        "a stopped watch lets the default action run"
    );
    assert_eq!(
        input_receiver.recv_timeout(Duration::from_secs(10)).err(),
        Some(mpsc::RecvTimeoutError::Disconnected),
        "each stopped watch ends its thread and sends nothing more"
    );
}

#[test]
fn a_late_painted_frame_that_names_no_floating_pane_move_keeps_the_move_drawn() {
    let tiled_pane_id = PaneId::new();
    let floating_slot_pane_id = PaneId::new();
    let mut mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(tiled_pane_id)]);
    mouse_frame
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            floating_slot_pane_id,
            Rect::from_origin_and_size(
                Point { column: 10, row: 4 },
                Size {
                    column_count: 40,
                    row_count: 12,
                },
            ),
            false,
        ));
    mouse_frame
        .mouse_panes
        .push(build_plain_mouse_pane(floating_slot_pane_id));
    let mut client = build_test_client();
    let current_time = Instant::now();
    // The grab handle sits on screen row 5, columns 11 and 12.
    client.handle_mouse(
        build_mouse_press(Point { column: 12, row: 5 }),
        &mouse_frame,
        current_time,
    );
    client.handle_mouse(
        build_mouse_drag(Point { column: 17, row: 6 }),
        &mouse_frame,
        current_time + Duration::from_secs(1),
    );
    let release_actions = client.handle_mouse(
        MouseInput {
            mouse_kind: MouseKind::Release(MouseButton::Left),
            position: Point { column: 17, row: 6 },
            modifier_flags: BindingModifierFlags::NONE,
        },
        &mouse_frame,
        current_time + Duration::from_secs(2),
    );
    let [MouseAction::MoveFloatingPane { command_id, .. }] = release_actions.as_slice() else {
        panic!("expected one floating pane move, got {release_actions:?}");
    };
    let moved_draft = Some(FloatingPaneMoveDraft {
        floating_pane_id: build_floating_pane_id(floating_slot_pane_id),

        top_left_cell: Point { column: 15, row: 5 },
    });
    let mut screen = build_failing_screen();
    let frame_before_the_move = build_test_painted_frame();
    let active_tab_id = frame_before_the_move.client_snapshot.active_tab_id;
    let mut frame_after_the_move = build_test_painted_frame();
    frame_after_the_move
        .client_snapshot
        .last_applied_floating_pane_move_command_id = Some(*command_id);
    screen.paint_driver.backend.should_fail_draw = true;

    assert_eq!(
        screen.draw_painted_frame(&mut client, Box::new(frame_before_the_move)),
        None,
        "the backend rejects the frame, and the frame stays pending"
    );
    screen.paint_driver.backend.should_fail_draw = false;
    screen
        .refresh(&mut client, Some(active_tab_id))
        .expect("the pending frame paints on the next attempt");
    assert_eq!(
        client
            .build_viewer_chrome(
                active_tab_id,
                &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
            )
            .floating_pane_move_draft,
        moved_draft,
        "a frame that names no move leaves the move drawn"
    );

    screen
        .draw_painted_frame(&mut client, Box::new(frame_after_the_move))
        .expect("the frame paints");
    assert_eq!(
        client
            .build_viewer_chrome(
                active_tab_id,
                &CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0)
            )
            .floating_pane_move_draft,
        None
    );
}

/// The instant `elapsed_duration` before the clock reading now.
///
/// # Panics
/// Panics when less than `elapsed_duration` passed since the clock's origin.
fn compute_instant_before_now(elapsed_duration: Duration) -> Instant {
    Instant::now()
        .checked_sub(elapsed_duration)
        .expect("the clock reads past the duration")
}

/// `<C-y>`, the chord the key-timing tests bind.
fn build_ctrl_y_chord() -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('y'))
}

/// Bind `<C-y>` to `core:new-tab` and `<C-y> a` to `core:close-tab` in
/// `client`'s normal mode, so `<C-y>` is a binding and a longer one's prefix.
fn bind_ambiguous_ctrl_y(client: &mut Client) {
    bind_core_actions_in_normal_mode(
        client,
        &[
            (KeySequence::from(build_ctrl_y_chord()), "new-tab"),
            (
                KeySequence::from_first_and_rest(
                    build_ctrl_y_chord(),
                    vec![build_plain_chord('a')],
                ),
                "close-tab",
            ),
        ],
        None,
    );
}

#[test]
fn a_key_read_after_the_ambiguity_deadline_fires_the_open_binding_and_then_resolves_alone() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    bind_ambiguous_ctrl_y(&mut client);
    let chord_timeout = client.keymap_catalog.get_chord_timeout();
    let ctrl_y_read_at = compute_instant_before_now(Duration::from_secs(2));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_ctrl_y_chord()),
        },
        ctrl_y_read_at,
    );
    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
        },
        ctrl_y_read_at + chord_timeout + Duration::from_millis(1),
    );

    let sent_requests: Vec<IpcRequest> = request_receiver.try_iter().collect();
    assert_eq!(sent_requests.len(), 2);
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = &sent_requests[0].request_kind
    else {
        panic!("the expired binding goes up as its command, got {sent_requests:?}");
    };
    assert_eq!(
        command_envelope.command,
        Command::NewTab(NewTabArgs::default())
    );
    assert_eq!(
        sent_requests[1].request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 0,
        },
        "`a` no longer continues the sequence and goes to the pane"
    );
    assert_eq!(client.get_pending_key_sequence(), None);
}

#[test]
fn a_key_read_before_the_ambiguity_deadline_continues_the_sequence_however_late_it_is_handled() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    bind_ambiguous_ctrl_y(&mut client);
    let ctrl_y_read_at = compute_instant_before_now(Duration::from_secs(2));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_ctrl_y_chord()),
        },
        ctrl_y_read_at,
    );
    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
        },
        ctrl_y_read_at + Duration::from_millis(100),
    );

    let sent_requests: Vec<IpcRequest> = request_receiver.try_iter().collect();
    assert_eq!(sent_requests.len(), 1);
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = &sent_requests[0].request_kind
    else {
        panic!("the completed sequence goes up as its command, got {sent_requests:?}");
    };
    assert_eq!(
        command_envelope.command,
        Command::CloseTab(CloseTabArgs::default())
    );
}

#[test]
fn a_pass_leaves_an_expired_deadline_alone_while_a_key_read_before_it_is_on_its_way() {
    // The input thread read a resize, then a key, both inside the 100 ms
    // deadline. The key has not reached the loop when the pass that handles
    // the resize ends past the deadline.
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    bind_core_actions_in_normal_mode(
        &mut client,
        &[
            (KeySequence::from(build_ctrl_y_chord()), "quit"),
            (
                KeySequence::from_first_and_rest(
                    build_ctrl_y_chord(),
                    vec![build_plain_chord('a')],
                ),
                "new-tab",
            ),
        ],
        Some(100),
    );
    assert_eq!(
        client.resolve_key(build_ctrl_y_chord(), build_input_read_stamp(Instant::now())),
        KeyOutcome::Pending
    );
    let resize_read_at = client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0)
        .read_at;
    client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0);
    thread::sleep(Duration::from_millis(150));
    let resized_viewport_size = Size {
        column_count: 100,
        row_count: 40,
    };

    let (attachment_ending, first_request_kind) = run_attachment_until_first_request(
        &mut client,
        &mut build_test_screen(),
        build_input_incoming(
            RuntimeEvent::Resize {
                client_id,
                viewport_size: resized_viewport_size,
                pane_area: None,
                can_pan_panes: false,
                cell_size: None,
            },
            resize_read_at,
        ),
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        first_request_kind,
        Ok(IpcRequestKind::Resize {
            viewport_size: resized_viewport_size,
            pane_area: Some(compute_core_pane_area(resized_viewport_size)),
            can_pan_panes: false,
            cell_size: None,
        })
    );
    assert_eq!(
        client.get_pending_key_sequence(),
        Some(&KeySequence::from(build_ctrl_y_chord())),
        "the sequence waits for the key on its way"
    );
}

#[test]
fn while_reconnecting_a_key_read_before_the_deadline_continues_the_sequence_after_it() {
    // `<C-y>` binds `core:quit` and opens `<C-y> a b`. The input thread read
    // `a` inside the 100 ms deadline, and `a` reaches the loop after it.
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    bind_core_actions_in_normal_mode(
        &mut viewer.client,
        &[
            (KeySequence::from(build_ctrl_y_chord()), "quit"),
            (
                KeySequence::from_first_and_rest(
                    build_ctrl_y_chord(),
                    vec![build_plain_chord('a'), build_plain_chord('b')],
                ),
                "new-tab",
            ),
        ],
        Some(100),
    );
    assert_eq!(
        viewer
            .client
            .resolve_key(build_ctrl_y_chord(), build_input_read_stamp(Instant::now())),
        KeyOutcome::Pending
    );
    let a_key_read_at = viewer
        .client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0)
        .read_at;
    thread::sleep(Duration::from_millis(150));
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
        },
        a_key_read_at,
    ));
    viewer.queue_incoming_event(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(stretch_result.err(), Some(AttachmentEnding::TerminalGone));
    assert_eq!(
        viewer.client.get_pending_key_sequence(),
        Some(&KeySequence::from_first_and_rest(
            build_ctrl_y_chord(),
            vec![build_plain_chord('a')]
        ))
    );
}

#[test]
fn while_reconnecting_a_key_read_after_the_deadline_fires_the_open_binding_first() {
    // `<C-y>` binds `core:quit` and opens `<C-y> a`. The deadline passed 1.5 s
    // before the input thread read `a`.
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    bind_core_actions_in_normal_mode(
        &mut viewer.client,
        &[
            (KeySequence::from(build_ctrl_y_chord()), "quit"),
            (
                KeySequence::from_first_and_rest(
                    build_ctrl_y_chord(),
                    vec![build_plain_chord('a')],
                ),
                "new-tab",
            ),
        ],
        Some(500),
    );
    let ctrl_y_read_at = compute_instant_before_now(Duration::from_secs(2));
    assert_eq!(
        viewer
            .client
            .resolve_key(build_ctrl_y_chord(), build_input_read_stamp(ctrl_y_read_at)),
        KeyOutcome::Pending
    );
    let a_key_read_at = viewer
        .client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0)
        .read_at;
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
        },
        a_key_read_at,
    ));
    viewer.queue_incoming_event(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting),
        "the quit fires before `a` is resolved"
    );
}

#[test]
fn a_key_the_loop_takes_lets_the_deadline_it_opens_wake_the_loop() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    bind_ambiguous_ctrl_y(&mut client);
    let which_key_delay = client.keymap_catalog.get_which_key_delay();
    let ctrl_y_read_at = client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0)
        .read_at;
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_ctrl_y_chord()),
        },
        ctrl_y_read_at,
    );

    assert_eq!(
        client.compute_next_key_wakeup(ctrl_y_read_at),
        Some(which_key_delay),
        "the hint deadline, the earlier of the two, runs from the read of `<C-y>`, and no key is on its way"
    );
}

#[test]
fn while_reconnecting_a_deadline_a_taken_key_opened_fires_once_it_passes() {
    // `<C-y>` binds `core:quit` and opens `<C-y> a`. The input thread read
    // `<C-y>` 150 ms before the loop takes it, past the 100 ms deadline.
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    bind_core_actions_in_normal_mode(
        &mut viewer.client,
        &[
            (KeySequence::from(build_ctrl_y_chord()), "quit"),
            (
                KeySequence::from_first_and_rest(
                    build_ctrl_y_chord(),
                    vec![build_plain_chord('a')],
                ),
                "new-tab",
            ),
        ],
        Some(100),
    );
    let ctrl_y_read_at = viewer
        .client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0)
        .read_at;
    thread::sleep(Duration::from_millis(150));
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_ctrl_y_chord()),
        },
        ctrl_y_read_at,
    ));
    viewer.queue_incoming_event(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        Vec::new(),
        attempt_rejoin,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting),
        "the quit fires before the queued quit event is read"
    );
}

#[test]
fn a_paste_read_after_the_ambiguity_deadline_goes_up_after_the_binding_the_deadline_fired() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    bind_ambiguous_ctrl_y(&mut client);
    let chord_timeout = client.keymap_catalog.get_chord_timeout();
    let ctrl_y_read_at = compute_instant_before_now(Duration::from_secs(2));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_ctrl_y_chord()),
        },
        ctrl_y_read_at,
    );
    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("typed"),
        },
        ctrl_y_read_at + chord_timeout + Duration::from_millis(1),
    );

    let sent_requests: Vec<IpcRequest> = request_receiver.try_iter().collect();
    assert_eq!(sent_requests.len(), 2);
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = &sent_requests[0].request_kind
    else {
        panic!("the expired binding goes up first, got {sent_requests:?}");
    };
    assert_eq!(
        command_envelope.command,
        Command::NewTab(NewTabArgs::default())
    );
    assert_eq!(
        sent_requests[1].request_kind,
        IpcRequestKind::Paste {
            pasted_text: String::from("typed"),
            painted_input_pane_moved_by_others_count: 0,
            input_sequence: None,
        }
    );
    assert_eq!(client.get_pending_key_sequence(), None);
}

#[test]
fn a_mouse_event_read_after_the_ambiguity_deadline_sends_the_earlier_round_then_the_binding() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    bind_ambiguous_ctrl_y(&mut client);
    let chord_timeout = client.keymap_catalog.get_chord_timeout();
    let ctrl_y_read_at = compute_instant_before_now(Duration::from_secs(2));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();
    let press_cell = get_content_cell(&mouse_frame, 0);

    // `<C-y>`, a press 50 ms after it, and a press 1 ms past the deadline, in
    // one pass.
    for (runtime_event, read_at) in [
        (
            RuntimeEvent::KeyInput {
                client_id,
                key_input: crate::tests::build_key_input_for_chord(build_ctrl_y_chord()),
            },
            ctrl_y_read_at,
        ),
        (
            RuntimeEvent::MouseInput {
                client_id,
                mouse_input: build_mouse_press(press_cell),
            },
            ctrl_y_read_at + Duration::from_millis(50),
        ),
        (
            RuntimeEvent::MouseInput {
                client_id,
                mouse_input: build_mouse_press(press_cell),
            },
            ctrl_y_read_at + chord_timeout + Duration::from_millis(1),
        ),
    ] {
        assert_eq!(
            handle_terminal_input_event(
                &mut client,
                &mut uplink,
                &mut cell_size_query,
                Some(&mouse_frame),
                None,
                TerminalInput {
                    runtime_events: vec![runtime_event],
                    read_stamp: build_input_read_stamp(read_at),
                },
                &mut sent_border_moves,
                &mut pending_mouse_actions,
            ),
            ControlFlow::Continue(())
        );
    }

    let clear_selection_command =
        Command::Visual(VisualCommand::ClearSelection(ClearSelectionArgs {
            pane_id,
        }));
    let sent_requests: Vec<IpcRequest> = request_receiver.try_iter().collect();
    assert_eq!(sent_requests.len(), 2);
    assert_eq!(
        sent_requests[0].request_kind,
        IpcRequestKind::Mouse(vec![WireMouseAction::Command(Box::new(
            clear_selection_command.clone()
        ))]),
        "the press read before the deadline goes up before the binding"
    );
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = &sent_requests[1].request_kind
    else {
        panic!("the expired binding follows the round, got {sent_requests:?}");
    };
    assert_eq!(
        command_envelope.command,
        Command::NewTab(NewTabArgs::default())
    );
    assert_eq!(
        pending_mouse_actions,
        vec![MouseAction::Command(Box::new(clear_selection_command))],
        "the press read after the deadline waits for the pass's round"
    );
}

#[test]
fn an_edge_scroll_step_due_before_a_key_was_read_goes_up_before_the_key() {
    let pane_id = PaneId::new();
    let mut mouse_pane = build_plain_mouse_pane(pane_id);
    mouse_pane.view_top_row_index = 100;
    let mouse_frame = build_mouse_frame(&[mouse_pane]);
    let press_cell = get_content_cell(&mouse_frame, 0);
    let content_rect = mouse_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .content_rect
        .expect("a visible pane");
    let below_pane_point = Point {
        column: press_cell.column,
        row: content_rect.origin.row + content_rect.size.row_count + 5,
    };
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let press_time = Instant::now();
    let drag_time = press_time + Duration::from_secs(1);
    client.handle_mouse(build_mouse_press(press_cell), &mouse_frame, press_time);
    client.handle_mouse(build_mouse_drag(below_pane_point), &mouse_frame, drag_time);
    let scroll_due_time = drag_time
        + client
            .compute_next_mouse_wakeup(drag_time)
            .expect("the pointer past the edge arms the scroll");
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::KeyInput {
                    client_id,
                    key_input: crate::tests::build_key_input_for_chord(build_plain_chord('x')),
                }],
                read_stamp: build_input_read_stamp(scroll_due_time),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );

    let request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|ipc_request| ipc_request.request_kind)
        .collect();
    assert_eq!(
        request_kinds,
        vec![
            IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                pane_id,
                is_scrolling_up: false,
                scroll_line_count: 1,
            }]),
            IpcRequestKind::Keyboard {
                key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                    'x'
                ))],
                painted_input_pane_moved_by_others_count: 0,
            },
        ]
    );
}

#[test]
fn a_tab_hover_that_lasted_its_delay_when_an_event_was_read_previews_its_tab() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let source_pane_id = PaneId::new();
    let source_tab_id = TabId::new();
    let destination_tab_id = TabId::new();
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id,
        source_tab_id: Some(source_tab_id),
        destination_tab_id: source_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    let hover_started_at = Instant::now();
    client.update_placement_tab_hover(Some(destination_tab_id), hover_started_at);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let resized_viewport_size = Size {
        column_count: 100,
        row_count: 40,
    };

    process_runtime_input(
        &mut client,
        &mut uplink,
        RuntimeEvent::Resize {
            client_id,
            viewport_size: resized_viewport_size,
            pane_area: None,
            can_pan_panes: false,
            cell_size: None,
        },
        hover_started_at + crate::PLACEMENT_TAB_HOVER_DELAY_DURATION,
    );

    let request_kinds: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|ipc_request| ipc_request.request_kind)
        .collect();
    assert_eq!(
        request_kinds,
        vec![IpcRequestKind::Resize {
            viewport_size: resized_viewport_size,
            pane_area: Some(compute_core_pane_area(resized_viewport_size)),
            can_pan_panes: false,
            cell_size: None,
        }]
    );
    assert_eq!(
        client.find_placement_preview_target(),
        Some(PanePlacementPreviewTarget {
            source_pane_id,
            destination_tab_id,
        })
    );
}

#[test]
fn while_reconnecting_a_paste_read_after_the_deadline_is_held_after_the_binding_it_fired() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    bind_ambiguous_ctrl_y(&mut viewer.client);
    let ctrl_y_read_at = compute_instant_before_now(Duration::from_secs(2));
    assert_eq!(
        viewer
            .client
            .resolve_key(build_ctrl_y_chord(), build_input_read_stamp(ctrl_y_read_at)),
        KeyOutcome::Pending
    );
    // The paste is stamped on the clock: the stretch judges no deadline at the
    // clock until it takes the paste.
    let paste_read_at = viewer
        .client
        .get_input_read_clock()
        .stamp_input_read(Instant::now(), 0)
        .read_at;
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("pasted"),
        },
        paste_read_at,
    ));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(
        held_inputs,
        vec![
            HeldInput::FiredBinding {
                dispatch_plan: DispatchPlan::Command(Box::new(Command::NewTab(
                    NewTabArgs::default(),
                ))),
                fired_action: build_core_fired_action("new-tab"),
            },
            HeldInput::Paste {
                pasted_text: String::from("pasted"),
                painted_input_pane_moved_by_others_count: 0
            },
        ]
    );
}

#[test]
fn a_tab_hover_in_placement_mode_starts_when_the_pointer_was_read_over_the_tab() {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let active_tab_id = mouse_frame.client_snapshot.active_tab_id;
    let tab_cell = (0..TEST_VIEWPORT_SIZE.column_count)
        .map(|column| Point { column, row: 0 })
        .find(|tabline_cell| {
            resolve_hit_region(mouse_frame.build_frame_layout(), *tabline_cell)
                == HitRegion::Tab {
                    tab_id: active_tab_id,
                }
        })
        .expect("the tabline draws the active tab");
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    client.placement_state.placement_mode = Some(PlacementMode {
        source_pane_id: pane_id,
        source_tab_id: Some(active_tab_id),
        destination_tab_id: active_tab_id,
        placement_direction: Direction::Right,
        placement_target: None,
        pending_placement_command_id: None,
    });
    let motion_read_at = compute_instant_before_now(Duration::from_secs(10));
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    assert_eq!(
        handle_terminal_input_event(
            &mut client,
            &mut uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: MouseInput {
                        mouse_kind: MouseKind::Motion,
                        position: tab_cell,
                        modifier_flags: BindingModifierFlags::NONE,
                    },
                }],
                read_stamp: build_input_read_stamp(motion_read_at),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        client.compute_next_placement_tab_hover_wakeup(motion_read_at),
        Some(crate::PLACEMENT_TAB_HOVER_DELAY_DURATION),
        "the hover delay runs from the read of the motion"
    );
}

#[test]
fn two_presses_read_further_apart_than_a_double_click_stay_single_clicks_however_close_they_are_handled(
) {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)]);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut sent_border_moves = Vec::new();
    let mut pending_mouse_actions = Vec::new();
    let first_press_read_at = compute_instant_before_now(Duration::from_secs(10));

    for press_read_at in [first_press_read_at, Instant::now()] {
        assert_eq!(
            handle_terminal_input_event(
                &mut client,
                &mut uplink,
                &mut cell_size_query,
                Some(&mouse_frame),
                None,
                TerminalInput {
                    runtime_events: vec![RuntimeEvent::MouseInput {
                        client_id,
                        mouse_input: build_mouse_press(get_content_cell(&mouse_frame, 0)),
                    }],
                    read_stamp: build_input_read_stamp(press_read_at),
                },
                &mut sent_border_moves,
                &mut pending_mouse_actions,
            ),
            ControlFlow::Continue(())
        );
    }

    let clear_selection_action = MouseAction::Command(Box::new(Command::Visual(
        VisualCommand::ClearSelection(ClearSelectionArgs { pane_id }),
    )));
    assert_eq!(
        pending_mouse_actions,
        vec![clear_selection_action.clone(), clear_selection_action],
        "a double click would also highlight the word under the second press"
    );
}

/// Two frames of one `60x20` tab, drawn centered in the `80x22` pane area at
/// offset `(10, 1)`. The first holds `left_pane_id` at `(0, 0)` `29x20` and
/// `undocked_pane_id` at `(31, 0)` `29x20`. The second holds `left_pane_id`
/// alone at `(0, 0)` `60x20`, and `undocked_pane_id` floating at `(16, 4)`
/// `48x13`.
fn build_undocked_pane_frames(
    left_pane_id: PaneId,
    undocked_pane_id: PaneId,
) -> (PaintedFrame, PaintedFrame) {
    let build_frame_slot = |pane_id, outer_rect: Rect| FrameSlot {
        pane_id,
        outer_rect,
        content_rect: Some(outer_rect.compute_inner_with_border()),
        is_visible: true,
        is_suppressed: false,
    };
    let half_size = Size {
        column_count: 29,
        row_count: 20,
    };
    let mut initial_frame = build_test_painted_frame();
    initial_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = Size {
        column_count: 60,
        row_count: 20,
    };
    initial_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots = vec![
        build_frame_slot(
            left_pane_id,
            Rect::from_origin_and_size(Point { column: 0, row: 0 }, half_size),
        ),
        build_frame_slot(
            undocked_pane_id,
            Rect::from_origin_and_size(Point { column: 31, row: 0 }, half_size),
        ),
    ];
    let mut undocked_frame = initial_frame.clone();
    undocked_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots = vec![build_frame_slot(
        left_pane_id,
        Rect::from_origin_and_size(
            Point { column: 0, row: 0 },
            Size {
                column_count: 60,
                row_count: 20,
            },
        ),
    )];
    undocked_frame.session_snapshot.floating_pane_slots =
        vec![build_one_pane_frame_floating_pane_slot(
            undocked_pane_id,
            Rect::from_origin_and_size(
                Point { column: 16, row: 4 },
                Size {
                    column_count: 48,
                    row_count: 13,
                },
            ),
            false,
        )];
    undocked_frame.session_snapshot.floating_panes = vec![FrameFloatingPane::Shown {
        floating_pane_id: build_floating_pane_id(undocked_pane_id),
        pane_id: undocked_pane_id,
    }];
    undocked_frame
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = Some(build_last_pane_placement(CommandId::new()));
    (initial_frame, undocked_frame)
}

/// Paint the first of [`build_undocked_pane_frames`] at `started_at`, record
/// the committed placement of its tab, and queue the second frame. Returns
/// the tab id and the queued second frame.
fn paint_undocked_pane_frames<B: Backend>(
    client: &mut Client,
    screen: &mut Screen<B>,
    undocked_pane_id: PaneId,
    started_at: Instant,
) -> (TabId, RenderSnapshot) {
    let (initial_frame, undocked_frame) =
        build_undocked_pane_frames(PaneId::new(), undocked_pane_id);
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        initial_frame.clone(),
    )));
    screen
        .commit_pending_snapshot(client, started_at)
        .expect("the first frame paints");
    let active_tab_id = initial_frame.client_snapshot.active_tab_id;
    let undocked_snapshot = build_render_snapshot(&build_received_painted_frame(undocked_frame));
    screen.pending_snapshot = Some(undocked_snapshot.clone());
    (active_tab_id, undocked_snapshot)
}

#[test]
fn an_undocked_pane_slides_from_its_tiled_box_to_its_floating_box() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    let (active_tab_id, undocked_snapshot) =
        paint_undocked_pane_frames(&mut client, &mut screen, undocked_pane_id, started_at);

    let undocked_mouse_frame = screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the undocked frame paints");
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_one_pane_floating_pane_slot(
            undocked_pane_id,
            Rect::from_origin_and_size(
                Point { column: 41, row: 1 },
                Size {
                    column_count: 29,
                    row_count: 20,
                },
            ),
            false
        )],
        "the slide starts at the tiled box moved by the (10, 1) letterbox offset"
    );
    assert_eq!(
        undocked_mouse_frame.session_snapshot.floating_pane_slots,
        undocked_snapshot.session_snapshot.floating_pane_slots,
        "mouse input is placed against the floating box during the slide"
    );

    let halfway_time = started_at + Duration::from_millis(80);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        Some(FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND)
    );
    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the slide repaints without a session frame");
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_one_pane_floating_pane_slot(
            undocked_pane_id,
            Rect::from_origin_and_size(
                Point { column: 19, row: 4 },
                Size {
                    column_count: 46,
                    row_count: 14,
                },
            ),
            false
        )],
        "80 ms into 160 ms the ease-out has covered 0.875 of the way"
    );

    let end_time = started_at + SLIDE_DURATION;
    screen
        .refresh_at(&mut client, Some(active_tab_id), end_time)
        .expect("the slide's last repaint draws the floating box");
    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            end_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
    assert_eq!(
        screen.refresh_at(
            &mut client,
            Some(active_tab_id),
            end_time + FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None,
        "a finished slide draws nothing more"
    );
}

#[test]
fn reduced_motion_draws_an_undocked_pane_at_its_floating_box_at_once() {
    let mut client = build_test_client();
    client.client_config.should_reduce_motion = true;
    let mut screen = build_test_screen();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    paint_undocked_pane_frames(&mut client, &mut screen, undocked_pane_id, started_at);

    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the undocked frame paints");

    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

#[test]
fn a_frame_that_floats_one_pane_and_drops_another_slides_only_the_floated_pane() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let left_pane_id = PaneId::new();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    let (initial_frame, mut undocked_frame) =
        build_undocked_pane_frames(left_pane_id, undocked_pane_id);
    undocked_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .pane_id = PaneId::new();
    let slide_start_slot = build_one_pane_floating_pane_slot(
        undocked_pane_id,
        Rect::from_origin_and_size(
            Point { column: 41, row: 1 },
            Size {
                column_count: 29,
                row_count: 20,
            },
        ),
        false,
    );
    let mut slide_start_frame = undocked_frame.clone();
    slide_start_frame.session_snapshot.floating_pane_slots =
        vec![build_one_pane_frame_floating_pane_slot(
            undocked_pane_id,
            slide_start_slot.outer_rect,
            false,
        )];
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        initial_frame,
    )));
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the first frame paints");

    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        undocked_frame,
    )));
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the frame that floats one pane paints");

    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![slide_start_slot],
        "the left pane leaves the tab without a floating slot, so only the floated pane slides"
    );
    let mut slide_start_client = build_test_client();
    let mut slide_start_screen = build_test_screen();
    slide_start_screen.pending_snapshot = Some(build_render_snapshot(
        &build_received_painted_frame(slide_start_frame),
    ));
    slide_start_screen
        .commit_pending_snapshot(&mut slide_start_client, started_at)
        .expect("the frame with the floating pane at the slide's start paints");
    assert_eq!(
        screen.paint_driver.backend.buffer(),
        slide_start_screen.paint_driver.backend.buffer(),
        "the screen draws the floated pane at the slide's box"
    );
}

#[test]
fn a_frame_that_floats_two_panes_slides_both_from_their_tiled_boxes() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let left_pane_id = PaneId::new();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    let (initial_frame, mut undocked_frame) =
        build_undocked_pane_frames(left_pane_id, undocked_pane_id);
    undocked_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .pane_id = PaneId::new();
    undocked_frame.session_snapshot.floating_pane_slots.insert(
        0,
        build_one_pane_frame_floating_pane_slot(
            left_pane_id,
            Rect::from_origin_and_size(
                Point { column: 18, row: 5 },
                Size {
                    column_count: 48,
                    row_count: 13,
                },
            ),
            false,
        ),
    );
    undocked_frame.session_snapshot.floating_panes.insert(
        0,
        FrameFloatingPane::Shown {
            floating_pane_id: build_floating_pane_id(left_pane_id),
            pane_id: left_pane_id,
        },
    );
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        initial_frame,
    )));
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the first frame paints");

    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        undocked_frame,
    )));
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the frame that floats both panes paints");

    let tiled_half_size = Size {
        column_count: 29,
        row_count: 20,
    };
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![
            build_one_pane_floating_pane_slot(
                left_pane_id,
                Rect::from_origin_and_size(Point { column: 10, row: 1 }, tiled_half_size),
                false
            ),
            build_one_pane_floating_pane_slot(
                undocked_pane_id,
                Rect::from_origin_and_size(Point { column: 41, row: 1 }, tiled_half_size),
                false
            ),
        ],
        "each pane starts its own slide at its tiled box moved by the (10, 1) letterbox offset"
    );
}

#[test]
fn a_paint_retry_keeps_one_slide_per_floated_pane() {
    let mut client = build_test_client();
    let mut screen = build_failing_screen();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    paint_undocked_pane_frames(&mut client, &mut screen, undocked_pane_id, started_at);
    screen.paint_driver.backend.should_fail_draw = true;
    assert_eq!(
        screen.commit_pending_snapshot(&mut client, started_at),
        None,
        "the backend rejects the frame, and the frame stays pending"
    );
    screen.paint_driver.backend.should_fail_draw = false;

    screen
        .commit_pending_snapshot(&mut client, started_at + Duration::from_millis(80))
        .expect("the pending frame paints on the next attempt");

    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_one_pane_floating_pane_slot(
            undocked_pane_id,
            Rect::from_origin_and_size(
                Point { column: 19, row: 4 },
                Size {
                    column_count: 46,
                    row_count: 14,
                },
            ),
            false
        )],
        "the slide that the rejected attempt started runs on from that attempt's time"
    );
}

/// The frames of [`build_undocked_pane_frames`] for a tab whose only pane is
/// `undocked_pane_id`: the first frame's tab holds the pane alone at
/// `(31, 0)` `29x20`. The second frame shows another tab, holding
/// `landing_pane_id` at `(0, 0)` `60x20`, with `undocked_pane_id` floating at
/// `(16, 4)` `48x13`.
fn build_sole_pane_undock_frames(
    landing_pane_id: PaneId,
    undocked_pane_id: PaneId,
) -> (PaintedFrame, PaintedFrame) {
    let (mut initial_frame, mut undocked_frame) =
        build_undocked_pane_frames(landing_pane_id, undocked_pane_id);
    initial_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .retain(|pane_slot| pane_slot.pane_id == undocked_pane_id);
    let landing_tab_id = TabId::new();
    undocked_frame.session_snapshot.active_tab_snapshot.tab_id = landing_tab_id;
    undocked_frame.client_snapshot.active_tab_id = landing_tab_id;
    (initial_frame, undocked_frame)
}

#[test]
fn an_undock_slide_with_no_tab_slide_keeps_the_screen_waking() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    let (initial_frame, undocked_frame) =
        build_sole_pane_undock_frames(PaneId::new(), undocked_pane_id);
    let landing_tab_id = undocked_frame.client_snapshot.active_tab_id;
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        initial_frame,
    )));
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the first frame paints");
    screen.pending_snapshot = Some(build_render_snapshot(&build_received_painted_frame(
        undocked_frame,
    )));
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the undocked frame paints");
    assert!(
        screen.layout_animation.is_none(),
        "the landing tab is not a tab the placement changed"
    );

    let halfway_time = started_at + Duration::from_millis(80);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        Some(FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND)
    );
    screen
        .refresh_at(&mut client, Some(landing_tab_id), halfway_time)
        .expect("the slide repaints without a session frame");
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_one_pane_floating_pane_slot(
            undocked_pane_id,
            Rect::from_origin_and_size(
                Point { column: 19, row: 4 },
                Size {
                    column_count: 46,
                    row_count: 14,
                },
            ),
            false
        )]
    );
}

#[test]
fn an_attached_viewer_redraws_an_undock_slide_with_no_new_session_frame() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let session_id = SessionId::new();
    let undocked_pane_id = PaneId::new();
    let (mut initial_frame, mut undocked_frame) =
        build_sole_pane_undock_frames(PaneId::new(), undocked_pane_id);
    for painted_frame in [&mut initial_frame, &mut undocked_frame] {
        painted_frame.session_snapshot.session_id = session_id;
        painted_frame.client_snapshot.client_id = client_id;
    }
    client.set_session_id(session_id);

    let draw_count = Arc::new(AtomicUsize::new(0));
    let failing_backend = FailingBackend::from_terminal_size_with_draw_count(
        TEST_VIEWPORT_SIZE,
        Arc::clone(&draw_count),
    );
    let mut screen = Screen::from_backend_and_viewport_size(failing_backend, TEST_VIEWPORT_SIZE);
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let producer_sender = incoming_sender.clone();
    let producer_draw_count = Arc::clone(&draw_count);
    let producer_thread = thread::spawn(move || -> Result<(), String> {
        let send_incoming = |incoming: Incoming| {
            producer_sender
                .send(incoming)
                .map_err(|send_error| send_error.to_string())
        };
        send_incoming(Incoming::Painted {
            connection_index: INITIAL_CONNECTION_INDEX,
            received_painted_frame: Box::new(build_received_painted_frame(initial_frame)),
        })?;
        if !wait_for_draw_count(&producer_draw_count, 1) {
            let _ = send_incoming(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            return Err(String::from("the first frame was not drawn"));
        }
        send_incoming(Incoming::Painted {
            connection_index: INITIAL_CONNECTION_INDEX,
            received_painted_frame: Box::new(build_received_painted_frame(undocked_frame)),
        })?;
        if !wait_for_draw_count(&producer_draw_count, 2) {
            let _ = send_incoming(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            return Err(String::from("the undocked frame was not drawn"));
        }
        if !wait_for_draw_count(&producer_draw_count, 3) {
            let _ = send_incoming(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
            return Err(String::from(
                "no slide frame was drawn without a new session event",
            ));
        }
        send_incoming(build_session_event_incoming(SessionEvent::Detached))
    });
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let attachment_ending = run_attachment(
        &build_local_home(),
        session_id,
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );
    producer_thread
        .join()
        .expect("the frame producer finished")
        .expect("the attachment drew both frames and a slide frame");

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
}

#[test]
fn a_connection_reset_ends_running_undock_slides() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    let (active_tab_id, _) =
        paint_undocked_pane_frames(&mut client, &mut screen, undocked_pane_id, started_at);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the undocked frame paints");

    screen.reset_connection();
    let halfway_time = started_at + Duration::from_millis(80);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the screen repaints the floating box");

    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
}

#[test]
fn a_placement_preview_ends_running_undock_slides() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let undocked_pane_id = PaneId::new();
    let started_at = Instant::now();
    let (active_tab_id, undocked_snapshot) =
        paint_undocked_pane_frames(&mut client, &mut screen, undocked_pane_id, started_at);
    screen
        .commit_pending_snapshot(&mut client, started_at)
        .expect("the undocked frame paints");
    let left_pane_id = undocked_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .pane_id;
    hold_same_tab_placement_preview(&mut client, &undocked_snapshot, left_pane_id);

    let halfway_time = started_at + Duration::from_millis(80);
    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the placement preview paints");

    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        Vec::new(),
        "the preview draws the floated pane at its floating box"
    );
    assert!(screen.floating_pane_slide_animations.is_empty());
}

// ---------------------------- the keys of one read go up in one request ----

/// The press of `key_chord` on `client`'s terminal, as one event of a read.
fn build_key_press_runtime_event(client: &Client, key_chord: KeyChord) -> RuntimeEvent {
    RuntimeEvent::KeyInput {
        client_id: client.get_client_id(),
        key_input: crate::tests::build_key_input_for_chord(key_chord),
    }
}

/// Every request [`handle_terminal_input_event`] sends for `runtime_events`,
/// the events of one read, oldest first, with a fresh terminal query state, no
/// painted frame and no held mouse actions.
fn list_requests_for_one_read(
    client: &mut Client,
    runtime_events: Vec<RuntimeEvent>,
) -> Vec<IpcRequestKind> {
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    assert_eq!(
        handle_terminal_input_event(
            client,
            &mut uplink,
            &mut cell_size_query,
            None,
            None,
            TerminalInput {
                runtime_events,
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );
    request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .collect()
}

/// The presses of `typed_text`, one unmodified key per character.
pub(super) fn build_key_inputs_for_text(typed_text: &str) -> Vec<KeyInput> {
    typed_text
        .chars()
        .map(|typed_character| {
            crate::tests::build_key_input_for_chord(build_plain_chord(typed_character))
        })
        .collect()
}

#[test]
fn the_keys_of_one_read_that_go_to_the_pane_go_up_in_one_request() {
    let mut client = build_test_client();
    let runtime_events = "é-a"
        .chars()
        .map(|typed_character| {
            build_key_press_runtime_event(&client, build_plain_chord(typed_character))
        })
        .collect();

    assert_eq!(
        list_requests_for_one_read(&mut client, runtime_events),
        vec![IpcRequestKind::Keyboard {
            key_inputs: build_key_inputs_for_text("é-a"),
            painted_input_pane_moved_by_others_count: 0,
        }]
    );
}

#[test]
fn a_bound_key_in_a_read_goes_up_between_the_keys_before_and_after_it() {
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let runtime_events = vec![
        build_key_press_runtime_event(&client, build_plain_chord('a')),
        build_key_press_runtime_event(&client, build_plain_chord('b')),
        build_key_press_runtime_event(&client, build_lock_chord()),
        build_key_press_runtime_event(&client, build_plain_chord('c')),
        build_key_press_runtime_event(&client, build_plain_chord('d')),
    ];

    let sent_request_kinds = list_requests_for_one_read(&mut client, runtime_events);

    let [keys_before_request_kind, IpcRequestKind::SubmitCommand {
        command_envelope: lock_command_envelope,
        ..
    }, keys_after_request_kind] = sent_request_kinds.as_slice()
    else {
        panic!("the keys, the lock, then the keys go up, not {sent_request_kinds:?}");
    };
    assert_eq!(
        *keys_before_request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: build_key_inputs_for_text("ab"),
            painted_input_pane_moved_by_others_count: 0,
        }
    );
    assert_eq!(
        lock_command_envelope.command,
        build_expected_lock_command(true)
    );
    assert_eq!(
        lock_command_envelope.command_source,
        CommandSource::from_key_binding(client_id)
    );
    assert_eq!(
        *keys_after_request_kind,
        IpcRequestKind::Keyboard {
            key_inputs: build_key_inputs_for_text("cd"),
            painted_input_pane_moved_by_others_count: 0,
        }
    );
}

#[test]
fn a_key_an_open_sequence_takes_ends_the_request_of_the_keys_before_it() {
    let mut client = build_test_client();
    // `<C-p>` is the default pane prefix: it opens a sequence, and `Esc`
    // leaves it.
    let runtime_events = vec![
        build_key_press_runtime_event(&client, build_plain_chord('a')),
        build_key_press_runtime_event(
            &client,
            KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p')),
        ),
        build_key_press_runtime_event(
            &client,
            KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        ),
        build_key_press_runtime_event(&client, build_plain_chord('b')),
    ];

    assert_eq!(
        list_requests_for_one_read(&mut client, runtime_events),
        vec![
            IpcRequestKind::Keyboard {
                key_inputs: build_key_inputs_for_text("a"),
                painted_input_pane_moved_by_others_count: 0,
            },
            IpcRequestKind::Keyboard {
                key_inputs: build_key_inputs_for_text("b"),
                painted_input_pane_moved_by_others_count: 0,
            },
        ]
    );
    assert_eq!(client.get_pending_key_sequence(), None);
}

#[test]
fn a_key_release_in_a_read_goes_up_in_the_request_of_its_read() {
    let mut client = build_test_client();
    let a_key_release_input = build_key_release_for_chord(build_plain_chord('a'));
    let runtime_events = vec![
        build_key_press_runtime_event(&client, build_plain_chord('a')),
        RuntimeEvent::KeyInput {
            client_id: client.get_client_id(),
            key_input: a_key_release_input.clone(),
        },
    ];

    assert_eq!(
        list_requests_for_one_read(&mut client, runtime_events),
        vec![IpcRequestKind::Keyboard {
            key_inputs: vec![
                crate::tests::build_key_input_for_chord(build_plain_chord('a')),
                a_key_release_input,
            ],
            painted_input_pane_moved_by_others_count: 0,
        }]
    );
}

#[test]
fn a_paste_in_a_read_goes_up_between_the_keys_before_and_after_it() {
    let mut client = build_test_client();
    let runtime_events = vec![
        build_key_press_runtime_event(&client, build_plain_chord('a')),
        RuntimeEvent::HostPaste {
            client_id: client.get_client_id(),
            pasted_text: String::from("pasted"),
        },
        build_key_press_runtime_event(&client, build_plain_chord('b')),
    ];

    assert_eq!(
        list_requests_for_one_read(&mut client, runtime_events),
        vec![
            IpcRequestKind::Keyboard {
                key_inputs: build_key_inputs_for_text("a"),
                painted_input_pane_moved_by_others_count: 0,
            },
            IpcRequestKind::Paste {
                pasted_text: String::from("pasted"),
                painted_input_pane_moved_by_others_count: 0,
                input_sequence: None,
            },
            IpcRequestKind::Keyboard {
                key_inputs: build_key_inputs_for_text("b"),
                painted_input_pane_moved_by_others_count: 0,
            },
        ]
    );
}

#[test]
fn each_read_of_keys_for_the_pane_reaches_it_in_one_write_at_every_split() {
    let typed_bytes = "echo 1 é-ü-ñ-ç\r".as_bytes();
    for split_index in 0..=typed_bytes.len() {
        let (event_sender, event_receiver) = mpsc::channel();
        let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
            InboxSink::from_event_sender(event_sender),
        )));
        let pty_backend: Arc<dyn PtyBackend> = fake_pty_backend.clone();
        let mut server = Server::from_runtime_parts(pty_backend, event_receiver, Arc::default());
        let server_client_id = create_session_with_attached_client(&mut server);
        let pane_id = fake_pty_backend.list_spawned_pane_ids()[0];
        let mut client = build_test_client();
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let mut cell_size_query =
            terminal::CellSizeQuery::from_current_measurement(None, false, false);
        let mut terminal_input_parser = Parser::default();
        let mut key_read_count = 0;

        for read_bytes in [&typed_bytes[..split_index], &typed_bytes[split_index..]] {
            terminal_input_parser.process_input_bytes(read_bytes, 0);
            let mut runtime_events = Vec::new();
            while let Some(tagged_event) = terminal_input_parser.remove_next_pending_event() {
                let terminal_event = tagged_event.event;
                let Event::Key(host_key_event) = terminal_event else {
                    panic!("typed text parses to keys only, not {terminal_event:?}");
                };
                runtime_events.push(RuntimeEvent::KeyInput {
                    client_id: client.get_client_id(),
                    key_input: decode_key_event(host_key_event),
                });
            }
            if runtime_events.is_empty() {
                continue;
            }
            key_read_count += 1;
            assert_eq!(
                handle_terminal_input_event(
                    &mut client,
                    &mut uplink,
                    &mut cell_size_query,
                    None,
                    None,
                    TerminalInput {
                        runtime_events,
                        read_stamp: build_input_read_stamp(Instant::now()),
                    },
                    &mut Vec::new(),
                    &mut Vec::new(),
                ),
                ControlFlow::Continue(())
            );
        }
        for sent_request in request_receiver.try_iter() {
            let IpcRequestKind::Keyboard { key_inputs, .. } = sent_request.request_kind else {
                panic!("typed text sends keys only, not {sent_request:?}");
            };
            server.handle_key_inputs(server_client_id, &key_inputs);
        }

        let pane_writes = fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes");
        assert_eq!(pane_writes.len(), key_read_count, "split at {split_index}");
        assert_eq!(pane_writes.concat(), typed_bytes, "split at {split_index}");
    }
}

#[test]
fn a_restart_holds_the_pane_keys_of_one_read_as_one_input() {
    let mut viewer = TestViewerWithoutLink::new();
    let client_id = viewer.client.get_client_id();
    let runtime_events = vec![
        build_key_press_runtime_event(&viewer.client, build_plain_chord('a')),
        build_key_press_runtime_event(&viewer.client, build_plain_chord('b')),
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: String::from("pasted"),
        },
        build_key_press_runtime_event(&viewer.client, build_plain_chord('c')),
    ];
    viewer.queue_incoming_event(Incoming::Input(Box::new(TerminalInput {
        runtime_events,
        read_stamp: build_input_read_stamp(Instant::now()),
    })));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, Vec::new(), attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(
        held_inputs,
        vec![
            HeldInput::Keyboard {
                key_inputs: build_key_inputs_for_text("ab"),
                painted_input_pane_moved_by_others_count: 0
            },
            HeldInput::Paste {
                pasted_text: String::from("pasted"),
                painted_input_pane_moved_by_others_count: 0
            },
            HeldInput::Keyboard {
                key_inputs: build_key_inputs_for_text("c"),
                painted_input_pane_moved_by_others_count: 0
            },
        ]
    );
}

#[test]
fn a_restart_hold_counts_each_key_of_a_read() {
    let mut input_hold = InputHold::default();
    for _ in 0..MAX_HELD_INPUT_COUNT - 1 {
        assert_eq!(
            input_hold.hold_input(HeldInput::Paste {
                pasted_text: String::from("p"),
                painted_input_pane_moved_by_others_count: 0
            }),
            Ok(())
        );
    }

    let two_key_input = HeldInput::Keyboard {
        key_inputs: build_key_inputs_for_text("ab"),
        painted_input_pane_moved_by_others_count: 0,
    };
    assert_eq!(
        input_hold.hold_input(two_key_input.clone()),
        Err(two_key_input)
    );
    assert_eq!(input_hold.held_input_count, MAX_HELD_INPUT_COUNT - 1);
    assert_eq!(
        input_hold.hold_input(HeldInput::Keyboard {
            key_inputs: build_key_inputs_for_text("a"),
            painted_input_pane_moved_by_others_count: 0
        }),
        Ok(())
    );
    assert_eq!(input_hold.held_input_count, MAX_HELD_INPUT_COUNT);
    assert_eq!(input_hold.held_inputs.len(), MAX_HELD_INPUT_COUNT);
}

/// The box [`build_minimized_pane_snapshots`] shows its floating pane in:
/// `(16, 4)` `48x13`.
const MINIMIZED_PANE_OUTER_RECT: Rect = Rect {
    origin: Point { column: 16, row: 4 },
    size: Size {
        column_count: 48,
        row_count: 13,
    },
};

/// Two frames of an `80x24` session whose one floating pane
/// `floating_slot_pane_id` is titled `htop`, over one tab with no pane. In the
/// first, the client shows the pane at [`MINIMIZED_PANE_OUTER_RECT`] with its
/// content and one image. In the second, the client minimized it.
fn build_minimized_pane_snapshots(
    floating_slot_pane_id: PaneId,
) -> (RenderSnapshot, RenderSnapshot) {
    let mut minimized_frame = build_test_painted_frame();
    minimized_frame.session_snapshot.floating_panes = vec![FrameFloatingPane::Minimized {
        floating_pane_id: build_floating_pane_id(floating_slot_pane_id),
        pane_id: floating_slot_pane_id,
        pane_name: Some(String::from("htop")),
        pane_folder: None,
        pane_count: NonZeroUsize::MIN,
        is_waiting: false,
    }];
    let mut shown_frame = minimized_frame.clone();
    shown_frame.session_snapshot.floating_pane_slots =
        vec![build_one_pane_frame_floating_pane_slot(
            floating_slot_pane_id,
            MINIMIZED_PANE_OUTER_RECT,
            false,
        )];
    shown_frame.session_snapshot.floating_panes = vec![FrameFloatingPane::Shown {
        floating_pane_id: build_floating_pane_id(floating_slot_pane_id),
        pane_id: floating_slot_pane_id,
    }];
    let mut shown_snapshot = build_render_snapshot(&build_received_painted_frame(shown_frame));
    shown_snapshot.pane_snapshots.push(PaneSnapshot {
        pane_name: Some(String::from("htop")),
        pane_folder: None,
        image_placement_snapshots: build_native_image_snapshot().pane_snapshots[0]
            .image_placement_snapshots
            .clone(),
        ..PaneSnapshot::from_empty_pane(floating_slot_pane_id)
    });
    let minimized_snapshot = build_render_snapshot(&build_received_painted_frame(minimized_frame));
    (shown_snapshot, minimized_snapshot)
}

/// The frame on the screen draws a pane only where the last paint drew it: a
/// visible slot of the painted tab, a visible slot of a floating pane the paint
/// drew, and a floating pane that slides to the tray. In pane placement mode
/// for a tiled pane, the floating pane is not drawn. Before the first paint,
/// and after the slide ends, it is not drawn.
#[test]
fn the_screen_draws_a_pane_only_where_the_last_paint_drew_it() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let is_drawn_before_paint = screen.is_pane_content_drawn(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    let is_drawn_when_shown = screen.is_pane_content_drawn(floating_slot_pane_id);
    let is_unknown_pane_drawn = screen.is_pane_content_drawn(PaneId::new());
    let tiled_pane_id = PaneId::new();
    screen
        .shown_tab_snapshot
        .as_mut()
        .expect("the painted tab")
        .layout_area
        .pane_slots
        .push(PaneSlot {
            pane_id: tiled_pane_id,
            outer_rect: CoreRect {
                origin: Point { column: 0, row: 0 },
                size: Size {
                    column_count: 10,
                    row_count: 5,
                },
            },
            content_rect: Some(CoreRect {
                origin: Point { column: 1, row: 1 },
                size: Size {
                    column_count: 8,
                    row_count: 3,
                },
            }),
            is_visible: true,
            is_suppressed: false,
        });
    let shown_chrome = &mut screen
        .shown_viewer_paint
        .as_mut()
        .expect("the painted chrome")
        .chrome;
    shown_chrome.is_pane_placement_visible = true;
    shown_chrome.placement_source_pane_id = Some(tiled_pane_id);
    let is_drawn_in_placement = screen.is_pane_content_drawn(floating_slot_pane_id);
    let is_placed_pane_drawn = screen.is_pane_content_drawn(tiled_pane_id);
    let shown_chrome = &mut screen
        .shown_viewer_paint
        .as_mut()
        .expect("the painted chrome")
        .chrome;
    shown_chrome.is_pane_placement_visible = false;
    shown_chrome.placement_source_pane_id = None;
    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);
    let is_drawn_while_sliding = screen.is_pane_content_drawn(floating_slot_pane_id);
    commit_test_snapshot(
        &mut client,
        &mut screen,
        &minimized_snapshot,
        started_at + Duration::from_secs(10),
    );
    let is_drawn_after_slide = screen.is_pane_content_drawn(floating_slot_pane_id);

    assert_eq!(
        [
            is_drawn_before_paint,
            is_drawn_when_shown,
            is_unknown_pane_drawn,
            is_drawn_in_placement,
            is_placed_pane_drawn,
            is_drawn_while_sliding,
            is_drawn_after_slide,
        ],
        [false, true, false, false, true, true, false]
    );
}

/// Paint `render_snapshot` on `screen` for `client` at `current_time`.
pub(super) fn commit_test_snapshot(
    client: &mut Client,
    screen: &mut Screen<TestBackend>,
    render_snapshot: &RenderSnapshot,
    current_time: Instant,
) -> MouseFrame {
    screen.pending_snapshot = Some(render_snapshot.clone());
    screen
        .commit_pending_snapshot(client, current_time)
        .expect("the frame paints")
}

/// The wire slot of a floating pane at `outer_rect` that holds `pane_id`
/// alone, with `is_pinned`: the layout area of
/// [`build_one_pane_floating_pane_slot`], as it travels.
fn build_one_pane_frame_floating_pane_slot(
    pane_id: PaneId,
    outer_rect: Rect,
    is_pinned: bool,
) -> FrameFloatingPaneSlot {
    let layout_area = build_one_pane_floating_pane_slot(pane_id, outer_rect, is_pinned).layout_area;
    FrameFloatingPaneSlot {
        floating_pane_id: build_floating_pane_id(pane_id),
        pane_id,
        outer_rect,
        is_pinned,
        layout_area: FrameLayoutArea {
            solved_size: layout_area.solved_size,
            pane_slots: layout_area
                .pane_slots
                .iter()
                .map(|pane_slot| FrameSlot {
                    pane_id: pane_slot.pane_id,
                    outer_rect: pane_slot.outer_rect,
                    content_rect: pane_slot.content_rect,
                    is_visible: pane_slot.is_visible,
                    is_suppressed: pane_slot.is_suppressed,
                })
                .collect(),
            stack_headers: layout_area.stack_headers,
            layout_mode: layout_area.layout_mode,
            is_every_pane_suppressed: layout_area.is_every_pane_suppressed,
            gap_cell_count: layout_area.gap_cell_count,
        },
    }
}

/// The slot a slide draws the floating pane `pane_id` of
/// [`build_minimized_pane_snapshots`] with, in the box `(column, row)`
/// `column_count x row_count`: its slot at [`MINIMIZED_PANE_OUTER_RECT`],
/// resized by [`FloatingPaneSlot::build_resized_slot`].
fn build_sliding_floating_pane_slot(
    pane_id: PaneId,
    column: u16,
    row: u16,
    column_count: u16,
    row_count: u16,
) -> FloatingPaneSlot {
    build_one_pane_floating_pane_slot(pane_id, MINIMIZED_PANE_OUTER_RECT, false).build_resized_slot(
        Rect::from_origin_and_size(
            Point { column, row },
            Size {
                column_count,
                row_count,
            },
        ),
    )
}

#[test]
fn a_minimized_pane_slides_into_the_cell_under_the_closed_trays_button() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);

    let minimized_mouse_frame =
        commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);

    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            16,
            4,
            48,
            13
        )],
        "the slide starts at the box the pane was drawn in"
    );
    assert_eq!(
        minimized_mouse_frame.session_snapshot.floating_pane_slots,
        Vec::new(),
        "mouse input is placed against the frame with the pane minimized"
    );
    let displayed_snapshot = build_displayed_render_snapshot(
        &minimized_snapshot,
        None,
        None,
        &screen.shown_animated_floating_pane_slots,
        &screen.floating_pane_minimize_animations,
    )
    .expect("the slide changes the painted frame");
    assert_eq!(
        displayed_snapshot.session_snapshot.floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            16,
            4,
            48,
            13
        )],
        "the painted frame draws the sliding pane on top"
    );
    assert_eq!(
        displayed_snapshot.find_pane_snapshot(floating_slot_pane_id),
        Some(&PaneSnapshot {
            pane_name: Some(String::from("htop")),
            pane_folder: None,
            ..PaneSnapshot::from_empty_pane(floating_slot_pane_id)
        }),
        "the slide draws the pane's last content without its image"
    );

    // 80 ms into 160 ms the ease-out has covered 0.875 of the way to the
    // pane-area cell (78, 0) under the button glyph at screen (78, 0).
    let halfway_time = started_at + Duration::from_millis(80);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            halfway_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        Some(FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND)
    );
    let active_tab_id = minimized_snapshot.client_snapshot.active_tab_id;
    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the slide repaints without a session frame");
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            70,
            1,
            7,
            2
        )]
    );

    let end_time = started_at + SLIDE_DURATION;
    screen
        .refresh_at(&mut client, Some(active_tab_id), end_time)
        .expect("the slide's last repaint draws no pane");
    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
    assert_eq!(screen.floating_pane_minimize_animations.len(), 0);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            end_time,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

#[test]
fn a_minimized_pane_slides_into_its_tile_while_the_tray_is_open() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    let shown_mouse_frame =
        commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    client.apply_client_action(
        ClientActionKind::ToggleFloatingPaneTray,
        Some(&shown_mouse_frame),
    );
    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);
    let active_tab_id = minimized_snapshot.client_snapshot.active_tab_id;

    screen
        .refresh_at(
            &mut client,
            Some(active_tab_id),
            started_at + Duration::from_millis(80),
        )
        .expect("the slide repaints without a session frame");

    // Tile 0 sits at screen (7, 2), pane-area (7, 1) 10x3.
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            8,
            1,
            15,
            5
        )]
    );
}

#[test]
fn a_restored_pane_slides_out_of_the_cell_under_the_closed_trays_button() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);

    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            78,
            0,
            1,
            1
        )]
    );
    screen
        .refresh_at(
            &mut client,
            Some(shown_snapshot.client_snapshot.active_tab_id),
            started_at + Duration::from_millis(80),
        )
        .expect("the slide repaints without a session frame");

    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            24,
            4,
            42,
            11
        )]
    );
}

#[test]
fn a_restored_floating_pane_slides_when_another_of_its_panes_takes_the_input() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let htop_pane_id = PaneId::new();
    let (shown_snapshot, mut minimized_snapshot) = build_minimized_pane_snapshots(htop_pane_id);
    // The minimized floating pane listed `vim` as the pane that takes the
    // input; the frame that restores it names `htop`.
    minimized_snapshot.session_snapshot.floating_panes = vec![FloatingPane::Minimized {
        floating_pane_id: build_floating_pane_id(htop_pane_id),
        pane_id: PaneId::new(),
        pane_name: Some(String::from("vim")),
        pane_folder: None,
        pane_count: NonZeroUsize::new(2).expect("two panes"),
        is_waiting: false,
    }];
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);

    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);

    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(htop_pane_id, 78, 0, 1, 1)]
    );
}

#[test]
fn a_restore_during_a_minimize_slides_back_from_where_the_minimize_reached() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);

    let restored_at = started_at + Duration::from_millis(80);
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, restored_at);

    assert_eq!(screen.floating_pane_minimize_animations.len(), 0);
    assert_eq!(
        screen.shown_animated_floating_pane_slots,
        vec![build_sliding_floating_pane_slot(
            floating_slot_pane_id,
            70,
            1,
            7,
            2
        )]
    );
}

#[test]
fn reduced_motion_minimizes_and_restores_a_pane_in_one_frame() {
    let mut client = build_test_client();
    client.client_config.should_reduce_motion = true;
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);

    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);
    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
    assert_eq!(screen.floating_pane_minimize_animations.len(), 0);
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at,
            FRAME_INTERVAL_DURATION_AT_60_FRAMES_PER_SECOND
        ),
        None
    );
}

#[test]
fn a_closed_floating_pane_starts_no_slide() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, mut closed_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    closed_snapshot.session_snapshot.floating_panes.clear();
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);

    commit_test_snapshot(&mut client, &mut screen, &closed_snapshot, started_at);

    assert_eq!(screen.shown_animated_floating_pane_slots, Vec::new());
    assert_eq!(screen.floating_pane_minimize_animations.len(), 0);
}

/// Run one local attachment of session `session_id` over `incoming_events`,
/// then a `Detached` event, and return the client. The client first takes
/// `attached_notification_queue` as the attach answer carried it.
fn run_attachment_over_notification_events(
    session_id: SessionId,
    attached_notification_queue: &NotificationQueue,
    incoming_events: Vec<Incoming>,
) -> Client {
    run_client_attachment_over_notification_events(
        build_test_client(),
        session_id,
        attached_notification_queue,
        incoming_events,
    )
}

/// [`run_attachment_over_notification_events`] with `client` as the viewer.
fn run_client_attachment_over_notification_events(
    client: Client,
    session_id: SessionId,
    attached_notification_queue: &NotificationQueue,
    incoming_events: Vec<Incoming>,
) -> Client {
    run_painted_attachment_over_notification_events(
        client,
        build_test_screen(),
        session_id,
        attached_notification_queue,
        incoming_events,
    )
}

/// [`run_client_attachment_over_notification_events`] on `screen`, which
/// holds the frame the viewer last painted.
fn run_painted_attachment_over_notification_events(
    mut client: Client,
    mut screen: Screen<TestBackend>,
    session_id: SessionId,
    attached_notification_queue: &NotificationQueue,
    incoming_events: Vec<Incoming>,
) -> Client {
    client
        .take_session_notification_queue(session_id, attached_notification_queue, &[], &|_| false)
        .expect("the attach answer's queue is the session's");
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    for incoming_event in incoming_events
        .into_iter()
        .chain([build_session_event_incoming(SessionEvent::Detached)])
    {
        incoming_sender
            .send(incoming_event)
            .expect("the loop's channel takes it");
    }
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);

    let attachment_ending = run_attachment(
        &build_local_home(),
        session_id,
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut cell_size_query,
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
    );

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    client
}

/// The owner, severity, text and repeat count of every entry `client`'s
/// notification history holds, oldest arrival first.
fn list_history_entries(
    client: &Client,
) -> Vec<(NotificationQueueOwner, NotificationSeverity, String, u32)> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|merged_entry| {
            (
                merged_entry.notification_id.owner,
                merged_entry.severity,
                merged_entry.text.clone(),
                merged_entry.repeat_count,
            )
        })
        .collect()
}

#[test]
fn each_rejection_posts_one_warning_led_by_the_action_its_key_fired() {
    let session_id = SessionId::new();
    let attached_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let tiled_pane_id = PaneId::new();

    let client = run_attachment_over_notification_events(
        session_id,
        &attached_notification_queue,
        vec![
            build_session_event_incoming(SessionEvent::CommandRejected {
                command_id: CommandId::new(),
                fired_action: Some(build_test_action_reference("resize-pane-left")),
                reject_reason: RejectReason::MinimumSize,
                help: None,
            }),
            build_session_event_incoming(SessionEvent::CommandRejected {
                command_id: CommandId::new(),
                fired_action: Some(build_test_action_reference("confirm-floating-pane-move")),
                reject_reason: RejectReason::InvalidState,
                help: Some(format!(
                    "{tiled_pane_id} is tiled. Only a floating pane moves this way."
                )),
            }),
            build_session_event_incoming(SessionEvent::CommandRejected {
                command_id: CommandId::new(),
                fired_action: None,
                reject_reason: RejectReason::InvalidState,
                help: None,
            }),
        ],
    );

    let client_owner = NotificationQueueOwner::Client(client.get_client_id());
    assert_eq!(
        list_history_entries(&client),
        vec![
            (
                client_owner,
                NotificationSeverity::Warning,
                String::from("core:resize-pane-left: below minimum size."),
                1,
            ),
            (
                client_owner,
                NotificationSeverity::Warning,
                format!(
                    "core:confirm-floating-pane-move: {tiled_pane_id} is tiled. Only a floating pane moves this way."
                ),
                1,
            ),
            (
                client_owner,
                NotificationSeverity::Warning,
                String::from("invalid in the current state."),
                1,
            ),
        ]
    );
}

#[test]
fn the_viewer_holds_each_session_post_once_and_a_resync_adds_only_what_it_missed() {
    let session_id = SessionId::new();
    let session_owner = NotificationQueueOwner::Session(session_id);
    let attached_notification_queue = NotificationQueue::from_owner(session_owner);
    let mut session_notification_queue = attached_notification_queue.clone();
    let first_entry = session_notification_queue
        .post_core_entry(
            NotificationSeverity::Error,
            "pane …a1b2 killed by signal 9.",
            None,
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    session_notification_queue.post_core_entry(
        NotificationSeverity::Warning,
        "koshi.kdl: unknown key `tab-bar`",
        None,
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );

    let client = run_attachment_over_notification_events(
        session_id,
        &attached_notification_queue,
        vec![
            build_session_event_incoming(SessionEvent::NotificationPosted {
                revision: 1,
                posted_entry: first_entry.clone(),
            }),
            build_session_event_incoming(SessionEvent::Resync {
                held_panes: Vec::new(),
                dropped_event_count: 1,
                notification_queue: session_notification_queue,
                held_command_rejections: Vec::new(),
                dropped_command_rejection_count: 0,
                download_offers: Vec::new(),
                pane_listening_ports: None,
                waiting_viewer_requests: Vec::new(),
            }),
            build_session_event_incoming(SessionEvent::NotificationPosted {
                revision: 1,
                posted_entry: first_entry,
            }),
        ],
    );

    assert_eq!(
        list_history_entries(&client),
        vec![
            (
                session_owner,
                NotificationSeverity::Error,
                String::from("pane …a1b2 killed by signal 9."),
                1,
            ),
            (
                session_owner,
                NotificationSeverity::Warning,
                String::from("koshi.kdl: unknown key `tab-bar`"),
                1,
            ),
        ]
    );
}

#[test]
fn a_resync_posts_each_held_rejection_run_once_with_its_count_and_counts_the_dropped_runs() {
    let session_id = SessionId::new();
    let attached_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));

    let client = run_attachment_over_notification_events(
        session_id,
        &attached_notification_queue,
        vec![
            build_session_event_incoming(SessionEvent::CommandRejected {
                command_id: CommandId::new(),
                fired_action: Some(build_test_action_reference("resize-pane-left")),
                reject_reason: RejectReason::MinimumSize,
                help: None,
            }),
            build_session_event_incoming(SessionEvent::Resync {
                held_panes: Vec::new(),
                dropped_event_count: 0,
                notification_queue: attached_notification_queue.clone(),
                held_command_rejections: vec![
                    HeldCommandRejection {
                        fired_action: Some(build_test_action_reference("resize-pane-left")),
                        reject_reason: RejectReason::MinimumSize,
                        help: None,
                        repeat_count: NonZeroU32::new(3).expect("3 is not zero"),
                    },
                    HeldCommandRejection {
                        fired_action: None,
                        reject_reason: RejectReason::TargetGone,
                        help: None,
                        repeat_count: NonZeroU32::MIN,
                    },
                ],
                dropped_command_rejection_count: 2,
                download_offers: Vec::new(),
                pane_listening_ports: None,
                waiting_viewer_requests: Vec::new(),
            }),
        ],
    );

    let client_owner = NotificationQueueOwner::Client(client.get_client_id());
    assert_eq!(
        list_history_entries(&client),
        vec![
            (
                client_owner,
                NotificationSeverity::Warning,
                String::from("core:resize-pane-left: below minimum size."),
                4,
            ),
            (
                client_owner,
                NotificationSeverity::Warning,
                String::from("target no longer exists."),
                1,
            ),
        ]
    );
    assert_eq!(
        client
            .get_notification_history()
            .build_notification_view()
            .dropped_entry_count,
        2
    );
}

#[test]
fn a_resync_carrying_another_sessions_queue_leaves_the_history_as_it_was() {
    let session_id = SessionId::new();
    let attached_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let mut foreign_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(SessionId::new()));
    foreign_notification_queue.post_core_entry(
        NotificationSeverity::Error,
        "pane …a1b2 killed by signal 9.",
        None,
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );

    let client = run_attachment_over_notification_events(
        session_id,
        &attached_notification_queue,
        vec![build_session_event_incoming(SessionEvent::Resync {
            held_panes: Vec::new(),
            dropped_event_count: 1,
            notification_queue: foreign_notification_queue,
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })],
    );

    assert_eq!(list_history_entries(&client), Vec::new());
}

#[test]
fn the_notification_center_binding_opens_the_center_and_sends_no_request() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.submit_bound_action(
            &mut client,
            build_core_fired_action("toggle-notification-center"),
            Some(&mouse_frame),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        client.get_notification_history().get_notification_center(),
        Some(NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: None,
            has_clearable_entries: false,
            has_cleared_entries: false,
            hidden_per_mille: 1000,
        })
    );
    assert_eq!(client.get_active_input_mode(), LockMode::NotificationCenter);
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

/// The commands `request_receiver` holds, oldest first. Every request must
/// be a `SubmitCommand`.
fn list_sent_commands(request_receiver: &mpsc::Receiver<IpcRequest>) -> Vec<Command> {
    request_receiver
        .try_iter()
        .map(|sent_request| match sent_request.request_kind {
            IpcRequestKind::SubmitCommand {
                command_envelope, ..
            } => command_envelope.command,
            other_request_kind => panic!("the binding sends a command, not {other_request_kind:?}"),
        })
        .collect()
}

#[test]
fn a_command_binding_fired_in_the_center_closes_it_and_sends_its_command() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    assert_eq!(
        uplink.submit_bound_action(
            &mut client,
            build_core_fired_action("toggle-notification-center"),
            Some(&mouse_frame),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        uplink.submit_bound_action(
            &mut client,
            build_core_fired_action("next-tab"),
            Some(&mouse_frame),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        list_sent_commands(&request_receiver),
        [Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Next,
            client_id: None,
        })]
    );
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn a_lock_binding_that_keeps_the_mode_closes_the_center() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    assert_eq!(
        uplink.submit_bound_action(
            &mut client,
            build_core_fired_action("toggle-notification-center"),
            Some(&mouse_frame),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        uplink.submit_bound_action(
            &mut client,
            build_core_fired_action("unlock"),
            Some(&mouse_frame),
        ),
        ControlFlow::Continue(())
    );

    assert_eq!(
        list_sent_commands(&request_receiver),
        [build_expected_lock_command(false)]
    );
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn a_continuous_command_fired_in_the_center_drops_the_prefix_it_rearmed() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let ctrl_y_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('y'));
    let h_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('h'));
    client.keymap_catalog = build_keymap_for_modes(
        &[(
            "notification-center",
            &[(
                KeySequence::from_first_and_rest(ctrl_y_chord, vec![h_chord]),
                "focus-pane-left",
            )],
        )],
        &KeybindingsConfig::default(),
    );
    client.open_notification_center(Some(&mouse_frame));
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let current_time = Instant::now();
    assert_eq!(
        client.resolve_key(ctrl_y_chord, build_input_read_stamp(current_time)),
        KeyOutcome::Pending
    );
    let KeyOutcome::Fire(fired_action) =
        client.resolve_key(h_chord, build_input_read_stamp(current_time))
    else {
        panic!("<C-y> h fires core:focus-pane-left in the center");
    };
    let rearmed_prefix = client.get_pending_key_sequence().cloned();

    assert_eq!(
        uplink.submit_bound_action(&mut client, fired_action, Some(&mouse_frame)),
        ControlFlow::Continue(())
    );

    assert_eq!(rearmed_prefix, Some(KeySequence::from(ctrl_y_chord)));
    assert_eq!(client.get_pending_key_sequence(), None);
    assert_eq!(
        list_sent_commands(&request_receiver),
        [Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Direction(Direction::Left),
            client_id: None,
        })]
    );
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
}

/// `mouse_frame` as `client` paints it now: with the viewer chrome `client`
/// holds.
fn paint_viewer_chrome(client: &mut Client, mouse_frame: &MouseFrame) -> MouseFrame {
    let mut painted_mouse_frame = mouse_frame.clone();
    painted_mouse_frame.viewer_chrome = client.build_viewer_chrome(
        mouse_frame.client_snapshot.active_tab_id,
        &mouse_frame.committed_regions,
    );
    painted_mouse_frame.drawn_notifications =
        client.build_drawn_notifications(painted_mouse_frame.build_frame_layout(), Instant::now());
    painted_mouse_frame
}

/// Handle one left press at `screen_point` as `client` reads it at
/// `read_at` over `painted_mouse_frame`, and return the mouse actions the
/// press leaves to write. The press must send no request.
fn press_once(
    client: &mut Client,
    painted_mouse_frame: &MouseFrame,
    screen_point: Point,
    read_at: Instant,
) -> Vec<MouseAction> {
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut cell_size_query = terminal::CellSizeQuery::from_current_measurement(None, false, false);
    let mut pending_mouse_actions = Vec::new();
    assert_eq!(
        handle_terminal_input_event(
            client,
            &mut uplink,
            &mut cell_size_query,
            Some(painted_mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: build_mouse_press(screen_point),
                }],
                read_stamp: build_input_read_stamp(read_at),
            },
            &mut Vec::new(),
            &mut pending_mouse_actions,
        ),
        ControlFlow::Continue(())
    );
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    pending_mouse_actions
}

#[test]
fn a_press_on_the_toast_close_control_beside_the_open_tray_withdraws_the_toast_and_keeps_the_tray()
{
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_with_open_tray(&mouse_frame);
    let open_floating_pane_tray = client.floating_pane_tray;
    client.post_core_notification(
        NotificationSeverity::Info,
        "pane …a1b2 exited 101",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(start + Duration::from_secs(1), false, &|_| false);
    let painted_mouse_frame = paint_viewer_chrome(&mut client, &mouse_frame);

    let pending_mouse_actions = press_once(
        &mut client,
        &painted_mouse_frame,
        Point { column: 76, row: 1 },
        start + Duration::from_secs(1),
    );
    client.advance_notification_clocks(start + Duration::from_secs(1), false, &|_| false);
    client.advance_notification_clocks(start + Duration::from_secs(2), false, &|_| false);

    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(client.floating_pane_tray, open_floating_pane_tray);
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        None
    );
    assert_eq!(
        client
            .get_notification_history()
            .list_merged_entries()
            .count(),
        1
    );
}

#[test]
fn a_press_on_the_notification_button_while_the_tray_is_open_closes_the_tray_and_opens_the_center()
{
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_with_open_tray(&mouse_frame);
    client.post_core_notification(
        NotificationSeverity::Info,
        "pane …a1b2 exited 101",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );
    let painted_mouse_frame = paint_viewer_chrome(&mut client, &mouse_frame);
    let button_cell = (0..TEST_VIEWPORT_SIZE.column_count)
        .map(|column| Point { column, row: 0 })
        .find(|cell| {
            resolve_hit_region(painted_mouse_frame.build_frame_layout(), *cell)
                == HitRegion::NotificationButton
        })
        .expect("the tabline draws the notification button");

    let pending_mouse_actions = press_once(
        &mut client,
        &painted_mouse_frame,
        button_cell,
        Instant::now(),
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(client.floating_pane_tray, None);
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(client.get_active_input_mode(), LockMode::NotificationCenter);
}

#[test]
fn a_press_on_the_notification_button_while_the_center_is_open_closes_it_and_sends_nothing() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.client_config.should_reduce_motion = true;
    client.post_core_notification(
        NotificationSeverity::Info,
        "pane …a1b2 exited 101",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );
    client.open_notification_center(Some(&mouse_frame));
    let painted_mouse_frame = paint_viewer_chrome(&mut client, &mouse_frame);
    let button_cell = (0..TEST_VIEWPORT_SIZE.column_count)
        .map(|column| Point { column, row: 0 })
        .find(|cell| {
            resolve_hit_region(painted_mouse_frame.build_frame_layout(), *cell)
                == HitRegion::NotificationButton
        })
        .expect("the tabline draws the notification button");

    let pending_mouse_actions = press_once(
        &mut client,
        &painted_mouse_frame,
        button_cell,
        Instant::now(),
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(
        client.get_notification_history().get_notification_center(),
        None
    );
    assert_eq!(client.floating_pane_tray, None);
}

#[test]
fn a_press_on_the_tray_button_while_the_center_is_open_closes_the_center_and_opens_the_tray() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.client_config.should_reduce_motion = true;
    client.open_notification_center(Some(&mouse_frame));
    let painted_mouse_frame = paint_viewer_chrome(&mut client, &mouse_frame);
    let tray_button_cell = (0..TEST_VIEWPORT_SIZE.column_count)
        .map(|column| Point { column, row: 0 })
        .find(|cell| {
            resolve_hit_region(painted_mouse_frame.build_frame_layout(), *cell)
                == HitRegion::FloatingPaneTrayButton
        })
        .expect("the tabline draws the tray button");

    let pending_mouse_actions = press_once(
        &mut client,
        &painted_mouse_frame,
        tray_button_cell,
        Instant::now(),
    );

    assert_eq!(pending_mouse_actions, Vec::new());
    assert_eq!(
        client.get_notification_history().get_notification_center(),
        None
    );
    assert!(client.floating_pane_tray.is_some());
    assert_eq!(client.get_active_input_mode(), LockMode::FloatingPaneTray);
}

/// The toast of the frame `screen` last drew, and the notification revision
/// that frame drew.
fn find_shown_toast_paint<B: Backend>(
    screen: &Screen<B>,
) -> Option<(Option<NotificationToast>, u64)> {
    screen.shown_viewer_paint.as_ref().map(|viewer_paint| {
        (
            viewer_paint.chrome.notification_toast.clone(),
            viewer_paint.notification_revision,
        )
    })
}

/// A top-right toast of one text row, `hidden_per_mille` thousandths past
/// the right edge.
fn build_one_row_toast(hidden_per_mille: u16) -> Option<NotificationToast> {
    Some(NotificationToast {
        toast_control: None,
        toast_position: ToastPosition::TopRight,
        text_row_count: 1,
        has_more_text_rows: false,
        hidden_per_mille,
    })
}

#[test]
fn a_refresh_advances_the_toast_clock_and_draws_each_step() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    post_one_row_notification(&mut client);
    let start = Instant::now();

    screen.refresh_at(&mut client, Some(active_tab_id), start);
    let first_paint = find_shown_toast_paint(&screen);
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_millis(500),
    );

    let revision = client.get_notification_history().get_revision();
    assert_eq!(first_paint, Some((build_one_row_toast(1000), revision)));
    assert_eq!(
        find_shown_toast_paint(&screen),
        Some((build_one_row_toast(125), revision))
    );
}

#[test]
fn a_refresh_drops_a_toast_about_a_pane_the_shown_frame_draws_before_it_shows() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    let drawn_pane_id = PaneId::new();
    screen
        .shown_tab_snapshot
        .as_mut()
        .expect("the painted tab")
        .layout_area
        .pane_slots
        .push(PaneSlot {
            pane_id: drawn_pane_id,
            outer_rect: CoreRect {
                origin: Point { column: 0, row: 0 },
                size: Size {
                    column_count: 10,
                    row_count: 5,
                },
            },
            content_rect: Some(CoreRect {
                origin: Point { column: 1, row: 1 },
                size: Size {
                    column_count: 8,
                    row_count: 3,
                },
            }),
            is_visible: true,
            is_suppressed: false,
        });
    let session_id = SessionId::new();
    let mut session_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    client
        .take_session_notification_queue(session_id, &session_notification_queue, &[], &|_| false)
        .expect("the attach answer's queue is the session's");
    let posted_entry = session_notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(drawn_pane_id),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    client
        .take_session_notification_post(
            session_notification_queue.get_revision(),
            posted_entry,
            &|_| false,
        )
        .expect("the post names the queue the viewer took");
    let queued_toast_number = client.get_notification_history().find_shown_toast_number();

    screen.refresh_at(&mut client, Some(active_tab_id), Instant::now());

    assert_eq!(queued_toast_number, Some(0));
    assert_eq!(
        client.get_notification_history().find_shown_toast_number(),
        None
    );
}

/// Post one `Info` entry to `client`'s own queue: a toast of one text row.
fn post_one_row_notification(client: &mut Client) {
    client.post_core_notification(
        NotificationSeverity::Info,
        "pane …a1b2 exited 1",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );
}

#[test]
fn the_toast_clock_stops_while_no_pane_has_room() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    let mut no_room_frame = build_test_painted_frame();
    no_room_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .is_every_pane_suppressed = true;
    let no_room_tab_id = no_room_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(no_room_frame))
        .expect("paint");
    post_one_row_notification(&mut client);
    let start = Instant::now();

    screen.refresh_at(&mut client, Some(no_room_tab_id), start);
    let wakeup_with_no_room = client.compute_next_notification_wakeup(start);
    screen.refresh_at(
        &mut client,
        Some(no_room_tab_id),
        start + Duration::from_secs(2),
    );
    let toast_with_no_room =
        client.build_notification_toast(&CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0));
    let roomy_frame = build_test_painted_frame();
    let roomy_tab_id = roomy_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(roomy_frame))
        .expect("paint");
    screen.refresh_at(
        &mut client,
        Some(roomy_tab_id),
        start + Duration::from_secs(3),
    );
    screen.refresh_at(
        &mut client,
        Some(roomy_tab_id),
        start + Duration::from_millis(3500),
    );

    assert_eq!(wakeup_with_no_room, None);
    assert_eq!(toast_with_no_room, build_one_row_toast(1000));
    assert_eq!(
        find_shown_toast_paint(&screen),
        Some((
            build_one_row_toast(125),
            client.get_notification_history().get_revision()
        ))
    );
}

#[test]
fn the_toast_clock_stops_while_the_viewport_has_no_cell() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    post_one_row_notification(&mut client);
    let start = Instant::now();

    client.set_viewport_size(Size {
        column_count: 0,
        row_count: 0,
    });
    screen.refresh_at(&mut client, Some(active_tab_id), start);
    let wakeup_with_no_cell = client.compute_next_notification_wakeup(start);
    client.set_viewport_size(TEST_VIEWPORT_SIZE);
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_secs(3),
    );
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_millis(3500),
    );

    assert_eq!(wakeup_with_no_cell, None);
    assert_eq!(
        find_shown_toast_paint(&screen),
        Some((
            build_one_row_toast(125),
            client.get_notification_history().get_revision()
        ))
    );
}

#[test]
fn the_toast_clock_stops_while_the_viewport_differs_from_the_shown_frames() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    post_one_row_notification(&mut client);
    let start = Instant::now();

    client.set_viewport_size(Size {
        column_count: 100,
        row_count: 30,
    });
    screen.refresh_at(&mut client, Some(active_tab_id), start);
    let wakeup_with_other_viewport = client.compute_next_notification_wakeup(start);
    client.set_viewport_size(TEST_VIEWPORT_SIZE);
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_secs(3),
    );
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_millis(3500),
    );

    assert_eq!(wakeup_with_other_viewport, None);
    assert_eq!(
        find_shown_toast_paint(&screen),
        Some((
            build_one_row_toast(125),
            client.get_notification_history().get_revision()
        ))
    );
}

#[test]
fn the_toast_clock_stops_while_the_pane_area_holds_no_row_for_the_first_text_row() {
    let compute_wakeup_at_row_count = |row_count| {
        let viewport_size = Size {
            column_count: 80,
            row_count,
        };
        let mut screen =
            Screen::from_backend_and_viewport_size(TestBackend::new(80, row_count), viewport_size);
        let mut client = build_test_client();
        client.set_viewport_size(viewport_size);
        let painted_frame = build_test_painted_frame_with_viewport_size(viewport_size);
        let active_tab_id = painted_frame.client_snapshot.active_tab_id;
        screen
            .draw_painted_frame(&mut client, Box::new(painted_frame))
            .expect("paint");
        post_one_row_notification(&mut client);
        let start = Instant::now();
        screen.refresh_at(&mut client, Some(active_tab_id), start);
        client.compute_next_notification_wakeup(start)
    };

    let wakeup_with_room = compute_wakeup_at_row_count(24);

    assert_ne!(wakeup_with_room, None);
    assert_eq!(compute_wakeup_at_row_count(5), wakeup_with_room);
    assert_eq!(compute_wakeup_at_row_count(4), None);
}

#[test]
fn the_toast_clock_stops_while_no_frame_shows() {
    let mut screen = build_test_screen();
    let mut client = build_test_client();
    post_one_row_notification(&mut client);
    let start = Instant::now();

    screen.refresh_at(&mut client, None, start);
    let wakeup_with_no_frame = client.compute_next_notification_wakeup(start);
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_secs(3),
    );
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_millis(3500),
    );

    assert_eq!(wakeup_with_no_frame, None);
    assert_eq!(
        find_shown_toast_paint(&screen),
        Some((
            build_one_row_toast(125),
            client.get_notification_history().get_revision()
        ))
    );
}

// --- Running a viewer action `koshi actions run` asked for ------------------

#[test]
fn a_requested_notification_center_toggle_opens_the_center_and_answers_ok() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.set_viewer_screen_requestable(true);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("toggle-notification-center")
                .expect("valid name"),
            Some(&mouse_frame),
        ),
        None
    );

    assert_eq!(client.get_active_input_mode(), LockMode::NotificationCenter);
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_requested_notification_center_toggle_in_a_session_on_another_machine_is_unauthorized_and_leaves_the_keys_to_the_pane(
) {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.set_viewer_screen_requestable(false);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("toggle-notification-center")
                .expect("valid name"),
            Some(&mouse_frame),
        ),
        Some(ClientActionRefusal {
            reject_reason: RejectReason::Unauthorized,
            help: "core:toggle-notification-center shows the questions and notices of this terminal. It runs only from this terminal's own keys in this session."
                .to_string(),
        })
    );

    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_requested_notification_center_toggle_over_the_keybinding_hint_popup_closes_it_and_opens_the_center(
) {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.set_viewer_screen_requestable(true);
    client.open_keybinding_hint_popup(false);
    assert!(client.get_keybinding_hint_popup_content().is_some());
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("toggle-notification-center")
                .expect("valid name"),
            Some(&mouse_frame),
        ),
        None
    );

    assert_eq!(client.get_keybinding_hint_popup_content(), None);
    assert_eq!(client.get_active_input_mode(), LockMode::NotificationCenter);
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_requested_action_that_builds_a_session_command_is_refused_and_sends_nothing() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("next-tab").expect("valid name"),
            Some(&mouse_frame),
        ),
        Some(ClientActionRefusal {
            reject_reason: RejectReason::InvalidState,
            help:
                "core:next-tab builds a session command. A viewer runs only viewer-local actions."
                    .to_string(),
        })
    );
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_requested_clipboard_upload_is_unauthorized_and_starts_no_upload() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("upload-clipboard-image").expect("valid name"),
            Some(&mouse_frame),
        ),
        Some(ClientActionRefusal {
            reject_reason: RejectReason::Unauthorized,
            help: "core:upload-clipboard-image reads or writes files on this machine. It runs only from this terminal's own keys."
                .to_string(),
        })
    );
    assert!(!uplink.paste_upload.is_holding_input());
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_requested_action_this_viewer_does_not_know_is_target_not_found() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("frob").expect("valid name"),
            Some(&mouse_frame),
        ),
        Some(ClientActionRefusal {
            reject_reason: RejectReason::TargetNotFound,
            help: "action core:frob is not registered".to_string(),
        })
    );
}

#[test]
fn a_requested_placement_action_in_normal_mode_is_refused_and_changes_nothing() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("select-pane-target-left").expect("valid name"),
            Some(&mouse_frame),
        ),
        Some(ClientActionRefusal {
            reject_reason: RejectReason::InvalidState,
            help: "core:select-pane-target-left runs only in pane-placement mode, and the client is in normal mode."
                .to_string(),
        })
    );
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_requested_close_of_a_center_that_is_closed_answers_ok_and_changes_nothing() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.set_viewer_screen_requestable(true);
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert_eq!(
        uplink.run_requested_client_action(
            &mut client,
            &ActionReference::from_core_action_name("close-notification-center")
                .expect("valid name"),
            Some(&mouse_frame),
        ),
        None
    );
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

/// A viewer that shows `Locked` while it waits for its `<C-l>` lock command
/// reads a `Resync`: it still shows `Locked` and waits for that command.
#[test]
fn a_resync_keeps_the_lock_command_the_viewer_waits_for() {
    let session_id = SessionId::new();
    let attached_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let mut client = build_test_client();
    let lock_command_id = CommandId::new();
    client.apply_lock_command(lock_command_id, LockMode::Locked);

    let client = run_client_attachment_over_notification_events(
        client,
        session_id,
        &attached_notification_queue,
        vec![build_session_event_incoming(SessionEvent::Resync {
            held_panes: Vec::new(),
            dropped_event_count: 1,
            notification_queue: attached_notification_queue.clone(),
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })],
    );

    assert_eq!(
        (client.get_lock_mode(), client.get_pending_lock_command_id()),
        (LockMode::Locked, Some(lock_command_id))
    );
}

/// A committed frame with typed pane 3, move count `4` and a dropped request
/// count that rose from `0` to `2` becomes the painted input view, sets the
/// read tag to `4`, and posts the dropped-keys warning, repeated twice.
#[test]
fn a_committed_frame_records_its_input_view_and_posts_the_dropped_keys_warning() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let third_pane_id = PaneId::new();
    let mut render_snapshot =
        crate::tests::build_render_snapshot(client.get_client_id(), LockMode::Normal, false);
    render_snapshot.client_snapshot.typed_pane_id = Some(third_pane_id);
    render_snapshot
        .client_snapshot
        .input_pane_moved_by_others_count = 4;
    render_snapshot.client_snapshot.dropped_input_request_count = 2;

    commit_test_snapshot(&mut client, &mut screen, &render_snapshot, Instant::now());

    assert_eq!(
        client.get_painted_input_view(),
        Some(PaintedInputView {
            typed_pane_id: Some(third_pane_id),
            input_pane_moved_by_others_count: 4,
            dropped_input_request_count: 2,
        })
    );
    assert_eq!(
        client
            .get_input_read_clock()
            .get_painted_input_pane_moved_by_others_count(),
        4
    );

    let posted_warnings: Vec<(String, u32)> = client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| {
            (
                notification_entry.text.clone(),
                notification_entry.repeat_count,
            )
        })
        .collect();
    assert_eq!(
        posted_warnings,
        vec![(crate::DROPPED_INPUT_NOTIFICATION_TEXT.to_owned(), 2)]
    );
}

/// The newest painted frame carries move count `1`. A notification center
/// binding and a session command binding, both typed against move count `0`,
/// run nothing, send nothing, and each post `<action>: your view changed as
/// you typed`. The same notification center binding typed against move count
/// `1` opens the center.
#[test]
fn a_binding_typed_against_an_older_painted_frame_runs_nothing_and_warns() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 1,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    let stale_center_flow = uplink.submit_bound_action(
        &mut client,
        build_core_fired_action("toggle-notification-center"),
        Some(&mouse_frame),
    );
    let stale_command_flow = uplink.submit_bound_action(
        &mut client,
        build_core_fired_action("next-tab"),
        Some(&mouse_frame),
    );

    assert_eq!(
        (stale_center_flow, stale_command_flow),
        (ControlFlow::Continue(()), ControlFlow::Continue(()))
    );
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(
        request_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    let posted_texts: Vec<String> = client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect();
    assert_eq!(
        posted_texts,
        vec![
            String::from("core:toggle-notification-center: your view changed as you typed."),
            String::from("core:next-tab: your view changed as you typed."),
        ]
    );

    let current_center_flow = uplink.submit_bound_action(
        &mut client,
        FiredAction {
            painted_input_pane_moved_by_others_count: 1,
            ..build_core_fired_action("toggle-notification-center")
        },
        Some(&mouse_frame),
    );

    assert_eq!(current_center_flow, ControlFlow::Continue(()));
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
}

fn build_peer_snapshot(color_index: u32, typed_pane_id: Option<PaneId>) -> PeerSnapshot {
    PeerSnapshot {
        client_id: ClientId::new(),
        color_index,
        label: format!("peer-{color_index}"),
        origin: ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        typed_pane_id,
        recent_input_pane_ids: Vec::new(),
    }
}

#[test]
fn an_animation_frame_draws_pane_chips_from_the_displayed_frame_and_no_tooltip() {
    let pane_id = PaneId::new();
    let mouse_frame = build_one_pane_mouse_frame(build_plain_mouse_pane(pane_id));
    let mut final_snapshot = build_render_snapshot_from_mouse_frame(&mouse_frame);
    final_snapshot.session_snapshot.peers = (1..=18)
        .map(|color_index| build_peer_snapshot(color_index, Some(pane_id)))
        .collect();
    let mut displayed_snapshot = final_snapshot.clone();
    let pane_slot = &mut displayed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0];
    pane_slot.outer_rect.origin.row += 2;
    if let Some(content_rect) = &mut pane_slot.content_rect {
        content_rect.origin.row += 2;
    }
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let viewport_area = RatatuiRect::new(
        0,
        0,
        TEST_VIEWPORT_SIZE.column_count,
        TEST_VIEWPORT_SIZE.row_count,
    );
    let theme = koshi_renderer::theme::Theme::default();
    let final_groups = solve_painted_client_chip_groups(
        &final_snapshot,
        &committed_regions,
        &ViewerChrome::default(),
        viewport_area,
        &theme,
    );
    let expected_mouse_hover = ClientChipHover::Pane {
        pane_id,
        is_on_stack_header: false,
        target: ClientChipHoverTarget::PeerClient {
            client_id: final_snapshot.session_snapshot.peers[0].client_id,
        },
        row_index: 1,
        start_column: 63,
    };
    let mut client = build_test_client();
    let final_frame_layout =
        final_snapshot.build_painted_frame_layout(ViewerChrome::default(), &committed_regions);
    let frame_with_groups = MouseFrame::from_snapshot(
        &final_snapshot,
        committed_regions.clone(),
        ViewerChrome::default(),
        client.build_drawn_notifications(final_frame_layout, Instant::now()),
        final_groups.clone(),
    );
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(Point { column: 63, row: 1 }),
        &frame_with_groups,
        Instant::now(),
    );
    assert_eq!(
        client.pointer_hover.tooltip_hover,
        Some(koshi_renderer::TooltipHover::ClientChip(
            expected_mouse_hover
        ))
    );
    let active_tab_id = displayed_snapshot.client_snapshot.active_tab_id;
    let mut viewer_paint = ViewerPaint::from_client(
        &client,
        active_tab_id,
        &displayed_snapshot,
        &committed_regions,
    );
    let pointer_hover_chip_groups = update_painted_pointer_hover(
        &mut client,
        &final_snapshot,
        &displayed_snapshot,
        false,
        &committed_regions,
        active_tab_id,
        &mut viewer_paint,
    );
    let displayed_layout = displayed_snapshot
        .build_painted_frame_layout(viewer_paint.chrome.clone(), &committed_regions);
    let displayed_chip = |column| {
        find_tooltip_hover(
            displayed_layout.clone(),
            &pointer_hover_chip_groups.painted_client_chip_groups,
            HitRegion::PaneBorder {
                pane_id,
                side: Direction::Up,
                corner_horizontal_side: None,
            },
            Point { column, row: 3 },
        )
    };
    assert_eq!(
        displayed_chip(63),
        Some(TooltipHover::ClientChip(ClientChipHover::Pane {
            pane_id,
            is_on_stack_header: false,
            target: ClientChipHoverTarget::PeerClient {
                client_id: final_snapshot.session_snapshot.peers[0].client_id,
            },
            row_index: 3,
            start_column: 63,
        }))
    );
    assert_eq!(
        displayed_chip(67),
        Some(TooltipHover::ClientChip(ClientChipHover::Pane {
            pane_id,
            is_on_stack_header: false,
            target: ClientChipHoverTarget::PeerClient {
                client_id: final_snapshot.session_snapshot.peers[1].client_id,
            },
            row_index: 3,
            start_column: 67,
        }))
    );
    assert_eq!(
        displayed_chip(71),
        Some(TooltipHover::ClientChip(ClientChipHover::Pane {
            pane_id,
            is_on_stack_header: false,
            target: ClientChipHoverTarget::PeerClient {
                client_id: final_snapshot.session_snapshot.peers[2].client_id,
            },
            row_index: 3,
            start_column: 71,
        }))
    );
    assert_eq!(
        displayed_chip(75),
        Some(TooltipHover::ClientChip(ClientChipHover::Pane {
            pane_id,
            is_on_stack_header: false,
            target: ClientChipHoverTarget::HiddenClients,
            row_index: 3,
            start_column: 75,
        }))
    );
    for blank_column in [66, 70, 74] {
        assert_eq!(displayed_chip(blank_column), None);
    }
    // The pane buttons end where the chips start.
    assert_eq!(
        displayed_chip(62),
        Some(TooltipHover::ChromeButton(ChromeButtonHover {
            chrome_button: ChromeButton::Pane {
                pane_id,
                pane_button: PaneButton::Close,
            },
            row_index: 3,
            start_column: 61,
        }))
    );
    assert_eq!(
        find_tooltip_hover(
            displayed_layout,
            &pointer_hover_chip_groups.painted_client_chip_groups,
            HitRegion::PaneBorder {
                pane_id,
                side: Direction::Up,
                corner_horizontal_side: None,
            },
            Point { column: 63, row: 1 },
        ),
        None
    );
    assert_eq!(viewer_paint.chrome.tooltip_hover, None);
    assert_eq!(
        build_frame_geometry_with_client_chip_groups(
            &displayed_snapshot,
            &committed_regions,
            &viewer_paint.chrome,
            viewport_area,
            &theme,
            &koshi_renderer::snapshot::KeymapHints::default(),
            pointer_hover_chip_groups.painted_client_chip_groups.clone(),
        )
        .get_tooltip(),
        None
    );

    let painted_mouse_frame = MouseFrame::from_snapshot(
        &final_snapshot,
        committed_regions.clone(),
        viewer_paint.chrome.clone(),
        client.build_drawn_notifications(
            final_snapshot
                .build_painted_frame_layout(viewer_paint.chrome.clone(), &committed_regions),
            Instant::now(),
        ),
        pointer_hover_chip_groups.mouse_frame_client_chip_groups,
    );
    assert_eq!(
        find_tooltip_hover(
            painted_mouse_frame.build_frame_layout(),
            &painted_mouse_frame.client_chip_groups,
            HitRegion::PaneBorder {
                pane_id,
                side: Direction::Up,
                corner_horizontal_side: None,
            },
            Point { column: 63, row: 1 },
        ),
        Some(TooltipHover::ClientChip(expected_mouse_hover))
    );
}

#[test]
fn one_frame_with_no_animation_solves_the_chip_groups_once_and_keeps_the_tooltip() {
    let pane_id = PaneId::new();
    let mouse_frame = build_one_pane_mouse_frame(build_plain_mouse_pane(pane_id));
    let mut render_snapshot = build_render_snapshot_from_mouse_frame(&mouse_frame);
    render_snapshot.session_snapshot.peers = (1..=18)
        .map(|color_index| build_peer_snapshot(color_index, Some(pane_id)))
        .collect();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let viewport_area = RatatuiRect::new(
        0,
        0,
        TEST_VIEWPORT_SIZE.column_count,
        TEST_VIEWPORT_SIZE.row_count,
    );
    let theme = koshi_renderer::theme::Theme::default();
    let expected_groups = solve_painted_client_chip_groups(
        &render_snapshot,
        &committed_regions,
        &ViewerChrome::default(),
        viewport_area,
        &theme,
    );
    let expected_hover = ClientChipHover::Pane {
        pane_id,
        is_on_stack_header: false,
        target: ClientChipHoverTarget::PeerClient {
            client_id: render_snapshot.session_snapshot.peers[0].client_id,
        },
        row_index: 1,
        start_column: 63,
    };
    let mut client = build_test_client();
    let render_frame_layout =
        render_snapshot.build_painted_frame_layout(ViewerChrome::default(), &committed_regions);
    let frame_with_groups = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions.clone(),
        ViewerChrome::default(),
        client.build_drawn_notifications(render_frame_layout, Instant::now()),
        expected_groups.clone(),
    );
    handle_mouse_and_update_pointer_hover(
        &mut client,
        build_mouse_motion(Point { column: 63, row: 1 }),
        &frame_with_groups,
        Instant::now(),
    );
    assert_eq!(
        client.pointer_hover.tooltip_hover,
        Some(koshi_renderer::TooltipHover::ClientChip(expected_hover))
    );
    let active_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let mut viewer_paint =
        ViewerPaint::from_client(&client, active_tab_id, &render_snapshot, &committed_regions);
    let pointer_hover_chip_groups = update_painted_pointer_hover(
        &mut client,
        &render_snapshot,
        &render_snapshot,
        true,
        &committed_regions,
        active_tab_id,
        &mut viewer_paint,
    );

    assert_eq!(
        pointer_hover_chip_groups.mouse_frame_client_chip_groups,
        pointer_hover_chip_groups.painted_client_chip_groups
    );
    assert_eq!(
        pointer_hover_chip_groups.mouse_frame_client_chip_groups,
        expected_groups
    );
    assert_eq!(
        viewer_paint.chrome.tooltip_hover,
        Some(koshi_renderer::TooltipHover::ClientChip(expected_hover))
    );
}

#[test]
fn a_key_press_while_reconnecting_closes_the_chip_tooltip_and_stays_held() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.client.pointer_hover.tooltip_hover = Some(koshi_renderer::TooltipHover::ClientChip(
        ClientChipHover::TabStrip {
            target: ClientChipHoverTarget::ViewerClient,
            row_index: 0,
            start_column: 57,
        },
    ));
    let client_id = viewer.client.get_client_id();
    let key_event = viewer.build_key_press_event(build_plain_chord('a'));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, vec![key_event], attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(viewer.client.pointer_hover.tooltip_hover, None);
    assert!(viewer.client.is_tooltip_closed_until_mouse_event);
    assert_eq!(
        held_inputs,
        vec![HeldInput::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 0,
        }]
    );
}

#[test]
fn a_mouse_event_while_reconnecting_closes_the_chip_tooltip() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.client.pointer_hover.tooltip_hover = Some(koshi_renderer::TooltipHover::ClientChip(
        ClientChipHover::TabStrip {
            target: ClientChipHoverTarget::ViewerClient,
            row_index: 0,
            start_column: 57,
        },
    ));
    let client_id = viewer.client.get_client_id();
    let mouse_event = RuntimeEvent::MouseInput {
        client_id,
        mouse_input: crate::mouse::tests::build_mouse_motion(Point { column: 0, row: 0 }),
    };
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result = viewer.run_without_link(
        LinkRecovery::RestartRejoin,
        vec![build_input_incoming(mouse_event, Instant::now())],
        attempt_rejoin,
    );

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    assert_eq!(viewer.client.pointer_hover.tooltip_hover, None);
    assert!(viewer.client.is_tooltip_closed_until_mouse_event);
    assert_eq!(held_inputs, Vec::new());
}

#[test]
fn a_pane_that_stops_waiting_or_closes_takes_its_toast_down_and_a_closed_pane_marks_its_entry_closed(
) {
    let session_id = SessionId::new();
    let session_owner = NotificationQueueOwner::Session(session_id);
    let attached_notification_queue = NotificationQueue::from_owner(session_owner);
    let pane_id = PaneId::new();
    let other_pane_id = PaneId::new();
    for (ending_event, is_toast_withdrawn, is_pane_closed) in [
        (
            SessionEvent::PaneAttentionCleared {
                pane_id,
                tab_id: Some(TabId::new()),
                client_id: Some(ClientId::new()),
            },
            true,
            false,
        ),
        (SessionEvent::PaneRemoved { pane_id }, true, true),
        (
            SessionEvent::PaneRemoved {
                pane_id: other_pane_id,
            },
            false,
            false,
        ),
    ] {
        let mut session_notification_queue = attached_notification_queue.clone();
        let posted_entry = session_notification_queue
            .post_core_entry(
                NotificationSeverity::Warning,
                "agents › pane …a1b2 · codex: blocked",
                build_blocked_pane_subject(pane_id),
                NonZeroU32::MIN,
                SystemTime::UNIX_EPOCH,
            )
            .clone();
        let posted_entry_id = posted_entry.notification_id;

        let mut client = run_attachment_over_notification_events(
            session_id,
            &attached_notification_queue,
            vec![
                build_session_event_incoming(SessionEvent::NotificationPosted {
                    revision: 1,
                    posted_entry,
                }),
                build_session_event_incoming(ending_event.clone()),
            ],
        );
        client.advance_notification_clocks(Instant::now(), false, &|_| false);

        assert_eq!(
            client.get_notification_history().find_shown_toast_number(),
            (!is_toast_withdrawn).then_some(0),
            "{ending_event:?}"
        );
        assert_eq!(
            client
                .get_notification_history()
                .find_entry_focus_pane_id(posted_entry_id),
            (!is_pane_closed).then_some(pane_id),
            "{ending_event:?}"
        );
        assert_eq!(
            list_history_entries(&client),
            vec![(
                session_owner,
                NotificationSeverity::Warning,
                String::from("agents › pane …a1b2 · codex: blocked"),
                1,
            )],
            "{ending_event:?}"
        );
    }
}

/// The subject of an entry that a `ProgramBlocked` raise of `pane_id` posted.
fn build_blocked_pane_subject(pane_id: PaneId) -> Option<NotificationSubject> {
    Some(NotificationSubject::Pane {
        pane_id,
        attention_reason_kind: Some(AttentionReasonKind::ProgramBlocked),
    })
}

#[test]
fn a_post_about_a_pane_the_painted_frame_draws_shows_no_toast() {
    let session_id = SessionId::new();
    let attached_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let (drawn_pane_id, hidden_pane_id) = (PaneId::new(), PaneId::new());
    let mut painted_snapshot =
        build_render_snapshot(&build_received_painted_frame(build_test_painted_frame()));
    painted_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .push(PaneSlot {
            pane_id: drawn_pane_id,
            outer_rect: CoreRect {
                origin: Point { column: 0, row: 0 },
                size: Size {
                    column_count: 10,
                    row_count: 5,
                },
            },
            content_rect: Some(CoreRect {
                origin: Point { column: 1, row: 1 },
                size: Size {
                    column_count: 8,
                    row_count: 3,
                },
            }),
            is_visible: true,
            is_suppressed: false,
        });
    for (pane_id, expected_toast_number) in [(drawn_pane_id, None), (hidden_pane_id, Some(0))] {
        let mut session_notification_queue = attached_notification_queue.clone();
        let posted_entry = session_notification_queue
            .post_core_entry(
                NotificationSeverity::Warning,
                "agents › pane …a1b2 · codex: blocked",
                build_blocked_pane_subject(pane_id),
                NonZeroU32::MIN,
                SystemTime::UNIX_EPOCH,
            )
            .clone();
        let mut screen = build_test_screen();
        commit_test_snapshot(
            &mut build_test_client(),
            &mut screen,
            &painted_snapshot,
            Instant::now(),
        );

        let client = run_painted_attachment_over_notification_events(
            build_test_client(),
            screen,
            session_id,
            &attached_notification_queue,
            vec![build_session_event_incoming(
                SessionEvent::NotificationPosted {
                    revision: 1,
                    posted_entry,
                },
            )],
        );

        assert_eq!(
            client.get_notification_history().find_shown_toast_number(),
            expected_toast_number,
            "the frame draws the pane: {}",
            pane_id == drawn_pane_id
        );
    }
}

#[test]
fn a_resync_takes_down_the_toast_of_a_pane_that_waits_no_more_and_shows_one_that_still_waits() {
    let session_id = SessionId::new();
    let attached_notification_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let (attended_pane_id, waiting_pane_id) = (PaneId::new(), PaneId::new());
    let mut session_notification_queue = attached_notification_queue.clone();
    let attended_entry = session_notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(attended_pane_id),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    let posted_revision = session_notification_queue.get_revision();
    session_notification_queue.post_core_entry(
        NotificationSeverity::Warning,
        "build › cargo test · failed — exit 101 after 2m 14s",
        build_blocked_pane_subject(waiting_pane_id),
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );

    let mut client = run_attachment_over_notification_events(
        session_id,
        &attached_notification_queue,
        vec![
            build_session_event_incoming(SessionEvent::NotificationPosted {
                revision: posted_revision,
                posted_entry: attended_entry,
            }),
            build_session_event_incoming(SessionEvent::Resync {
                dropped_event_count: 1,
                notification_queue: session_notification_queue,
                held_panes: vec![
                    HeldPane {
                        pane_id: attended_pane_id,
                        is_waiting: false,
                    },
                    HeldPane {
                        pane_id: waiting_pane_id,
                        is_waiting: true,
                    },
                ],
                held_command_rejections: Vec::new(),
                dropped_command_rejection_count: 0,
                download_offers: Vec::new(),
                pane_listening_ports: None,
                waiting_viewer_requests: Vec::new(),
            }),
        ],
    );
    client.advance_notification_clocks(Instant::now(), false, &|_| false);

    assert_eq!(
        client.get_notification_history().find_shown_toast_number(),
        Some(1)
    );
}

#[test]
fn a_refresh_that_starts_a_blocked_program_toast_writes_one_bel_before_the_frame() {
    let frame_write_recorder = crate::terminal::tests::FrameWriteRecorder::default();
    let mut screen = Screen::with_graphics_support(
        terminal::PaintDriver::from_backend(
            TestBackend::new(
                TEST_VIEWPORT_SIZE.column_count,
                TEST_VIEWPORT_SIZE.row_count,
            ),
            TEST_VIEWPORT_SIZE,
        ),
        terminal::TerminalOutput::from_terminal_sink(Box::new(frame_write_recorder.clone())),
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Unsupported,
        None,
        Arc::new(|| {}),
    );
    let mut client = build_test_client();
    client.set_output_terminal(true);
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    let session_id = SessionId::new();
    let mut session_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    client
        .take_session_notification_queue(session_id, &session_queue, &[], &|_| false)
        .expect("take the attach queue");
    let posted_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(PaneId::new()),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    client
        .take_session_notification_post(session_queue.get_revision(), posted_entry, &|_| false)
        .expect("take the post");
    let bell_write = ATTENTION_BELL_BYTES.to_vec();
    frame_write_recorder.take_frame_writes();
    let start = Instant::now();

    screen.refresh_at(&mut client, Some(active_tab_id), start);
    let starting_writes = frame_write_recorder.take_frame_writes();
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        start + Duration::from_millis(500),
    );
    let sliding_writes = frame_write_recorder.take_frame_writes();

    assert_eq!(starting_writes, vec![bell_write]);
    assert_eq!(
        sliding_writes,
        Vec::<Vec<u8>>::new(),
        "the next step of the same toast writes no BEL"
    );
}

/// The consent that allows remote actions with automatic forwards on or
/// off, as `should_auto_forward_ports` says.
fn build_remote_action_consent(should_auto_forward_ports: bool) -> ViewerConsent {
    ViewerConsent {
        can_server_act_on_viewer: true,
        should_auto_forward_ports,
        can_server_write_clipboard: true,
        should_show_system_notifications: false,
    }
}

/// One pane listening port of a `vite` program, dialed on `127.0.0.1`.
fn build_test_pane_listening_port(port: u16) -> PaneListeningPort {
    PaneListeningPort {
        pane_id: PaneId::from_uuid(uuid::Uuid::from_u128(0xa1b2)),
        port,
        connect_host: "127.0.0.1".to_string(),
        program_name: "vite".to_string(),
    }
}

/// A remote home at an address no test server listens on.
fn build_unreachable_remote_home() -> Home {
    Home::Remote {
        saved_server_handle: build_test_server_handle("127.0.0.1:1"),
    }
}

#[test]
fn a_consent_that_turns_automatic_forwards_off_stops_them_and_goes_out_at_once() {
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = build_remote_action_consent(true);
    uplink.is_automatic_forwarding_on = true;
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);

    uplink.send_viewer_consent(build_remote_action_consent(false));

    let Ok(forward_worker::ForwardWorkerJob::StopAutomaticForwards) =
        forward_job_receiver.try_recv()
    else {
        panic!("the consent queues one StopAutomaticForwards job");
    };
    assert_eq!(
        forward_job_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
    assert!(!uplink.is_automatic_forwarding_on);
    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        vec![IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::SetViewerConsent {
                viewer_consent: build_remote_action_consent(false),
            },
        }]
    );
}

#[test]
fn a_consent_with_automatic_forwards_off_stops_the_forwards_even_when_the_session_heard_it() {
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = build_remote_action_consent(false);
    uplink.is_automatic_forwarding_on = true;
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);

    uplink.send_viewer_consent(build_remote_action_consent(false));

    let Ok(forward_worker::ForwardWorkerJob::StopAutomaticForwards) =
        forward_job_receiver.try_recv()
    else {
        panic!("the consent queues one StopAutomaticForwards job");
    };
    assert_eq!(
        request_receiver.try_iter().collect::<Vec<IpcRequest>>(),
        Vec::<IpcRequest>::new(),
        "the session already holds this consent"
    );
}

#[test]
fn a_consent_with_automatic_forwards_off_queues_no_stop_while_forwarding_is_off() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = build_remote_action_consent(true);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);

    uplink.send_viewer_consent(build_remote_action_consent(false));

    assert_eq!(
        forward_job_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_consent_that_refuses_remote_actions_ends_every_forward_even_when_the_session_heard_it() {
    let refusing_consent = ViewerConsent {
        can_server_act_on_viewer: false,
        should_auto_forward_ports: false,
        can_server_write_clipboard: true,
        should_show_system_notifications: false,
    };
    for sent_viewer_consent in [build_remote_action_consent(true), refusing_consent] {
        let (request_sender, _request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        uplink.sent_viewer_consent = sent_viewer_consent;
        uplink.is_automatic_forwarding_on = true;
        let (forward_job_sender, forward_job_receiver) = mpsc::channel();
        uplink.forward_job_sender = Some(forward_job_sender);

        uplink.send_viewer_consent(refusing_consent);

        let Ok(forward_worker::ForwardWorkerJob::EndForwardsWithoutPermission) =
            forward_job_receiver.try_recv()
        else {
            panic!("the consent queues one EndForwardsWithoutPermission job");
        };
        assert_eq!(
            forward_job_receiver.try_recv().map(|_| ()),
            Err(mpsc::TryRecvError::Empty)
        );
        assert!(!uplink.is_automatic_forwarding_on);
    }
}

#[test]
fn a_config_read_with_no_link_ends_the_forwards_it_does_not_allow() {
    let mut viewer = TestViewerWithoutLink::new();
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);
    let leftover_events = vec![
        build_local_echo_config_change(LocalEchoMode::Auto),
        viewer.build_key_press_event(build_quit_chord()),
    ];

    let stretch_result = viewer.run_without_link_on_uplink(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        leftover_events,
        attempt_rejoin,
        &mut uplink,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    let Ok(forward_worker::ForwardWorkerJob::EndForwardsWithoutPermission) =
        forward_job_receiver.try_recv()
    else {
        panic!("a config that allows nothing ends every forward");
    };
}

#[test]
fn a_consent_that_turns_automatic_forwards_on_queues_no_job() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = build_remote_action_consent(false);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);

    uplink.send_viewer_consent(build_remote_action_consent(true));

    assert_eq!(
        forward_job_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_received_port_set_goes_to_the_worker_only_while_automatic_forwards_are_on() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);
    let home = build_unreachable_remote_home();

    uplink.sent_viewer_consent = build_remote_action_consent(false);
    uplink.note_pane_listening_ports_received(&home, vec![build_test_pane_listening_port(5173)]);
    assert_eq!(
        forward_job_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
    assert!(!uplink.is_automatic_forwarding_on);

    uplink.sent_viewer_consent = build_remote_action_consent(true);
    uplink.note_pane_listening_ports_received(&home, vec![build_test_pane_listening_port(5173)]);
    let Ok(forward_worker::ForwardWorkerJob::SetDesiredPorts { desired_ports }) =
        forward_job_receiver.try_recv()
    else {
        panic!("a received set queues one SetDesiredPorts job");
    };
    assert_eq!(desired_ports, vec![build_test_pane_listening_port(5173)]);
    assert!(uplink.is_automatic_forwarding_on);
}

#[test]
fn an_empty_port_set_with_no_worker_starts_no_worker() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = build_remote_action_consent(true);

    uplink.note_pane_listening_ports_received(&build_unreachable_remote_home(), Vec::new());

    assert_eq!(uplink.forward_job_sender.map(|_| ()), None);
}

#[test]
fn a_pane_forward_start_queues_on_the_worker() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.sent_viewer_consent = build_remote_action_consent(false);
    uplink.set_transfer_ticket(Some(ConnectionToken::generate()));
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);
    let listen_end = koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
        bind_address: None,
        port: 5173,
    };
    let connect_end = koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
        host: "127.0.0.1".to_string(),
        port: 5173,
    };

    let settled_outcome = uplink.take_forward_start(
        &build_unreachable_remote_home(),
        41,
        koshi_ipc::forward_stream::ForwardDirection::ViewerListen,
        listen_end.clone(),
        connect_end.clone(),
    );

    assert_eq!(settled_outcome, None);
    let Ok(forward_worker::ForwardWorkerJob::StartPaneForward {
        forward_start_request_id,
        direction,
        listen_end: queued_listen_end,
        connect_end: queued_connect_end,
    }) = forward_job_receiver.try_recv()
    else {
        panic!("the start queues one StartPaneForward job");
    };
    assert_eq!(forward_start_request_id, 41);
    assert_eq!(
        direction,
        koshi_ipc::forward_stream::ForwardDirection::ViewerListen
    );
    assert_eq!(queued_listen_end, listen_end);
    assert_eq!(queued_connect_end, connect_end);
}

#[test]
fn ending_every_forward_waits_for_the_worker_and_drops_its_queue() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let mut uplink = build_test_uplink(request_sender);
    uplink.install_forward_worker(
        AttachedForwardCarrier::new(
            build_test_server_handle("127.0.0.1:1"),
            "test-fingerprint".to_string(),
            port_lock_directory.path().to_path_buf(),
        ),
        "desk".to_string(),
    );

    assert!(uplink.end_all_forwards(Instant::now() + Duration::from_secs(30)));
    assert_eq!(uplink.forward_job_sender.map(|_| ()), None);
}

#[test]
fn ending_every_forward_gives_up_at_its_deadline() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);

    assert!(!uplink.end_all_forwards(Instant::now() + Duration::from_millis(100)));
    drop(forward_job_receiver);
}

#[test]
fn ending_every_forward_with_no_worker_answers_at_once() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    assert!(uplink.end_all_forwards(Instant::now()));
}

#[test]
fn a_silent_link_tells_the_forward_worker_to_drop_its_link() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);

    uplink.end_silent_connections();

    let Ok(forward_worker::ForwardWorkerJob::DropForwardLink) = forward_job_receiver.try_recv()
    else {
        panic!("a silent link queues one DropForwardLink job");
    };
    assert_eq!(
        forward_job_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
}

/// A connected loopback socket and its peer, whose reads wait 10 seconds at
/// most.
pub(super) fn build_attempt_socket() -> (std::net::TcpStream, std::net::TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the listener");
    let attempt_socket =
        std::net::TcpStream::connect(listener.local_addr().expect("the listener address"))
            .expect("connect the pair");
    let (peer_socket, _) = listener.accept().expect("accept the pair");
    peer_socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout is set");
    (attempt_socket, peer_socket)
}

#[test]
fn a_lost_link_tells_the_forward_worker() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (forward_job_sender, forward_job_receiver) = mpsc::channel();
    uplink.forward_job_sender = Some(forward_job_sender);
    let mut client = build_test_client();

    uplink.note_link_lost(&mut client);

    let Ok(forward_worker::ForwardWorkerJob::NoteAttachLinkLost) = forward_job_receiver.try_recv()
    else {
        panic!("a lost link queues one NoteAttachLinkLost job");
    };
    assert_eq!(
        forward_job_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_bare_join_with_no_session_names_the_start_of_each_server_that_can_start_one() {
    assert_eq!(
        build_no_local_session_error(&[]).to_string(),
        "no koshi session is running"
    );
    assert_eq!(
        build_no_local_session_error(&["desk".to_string(), "studio".to_string()]).to_string(),
        "no koshi session is running. To start one on a saved server, run `koshi --remote desk` or `koshi --remote studio`."
    );
}

/// A tab's last pane placement, committed by `command_id`, that names no pane.
fn build_last_pane_placement(command_id: CommandId) -> LastPanePlacement {
    LastPanePlacement {
        command_id,
        source_pane_ids: Vec::new(),
    }
}

/// A screen whose every frame byte goes to the returned recorder.
fn build_recorded_screen() -> (
    Screen<terminal::TerminalOutputBackend>,
    crate::terminal::tests::FrameWriteRecorder,
) {
    let frame_write_recorder = crate::terminal::tests::FrameWriteRecorder::default();
    let frame_output =
        terminal::TerminalOutput::from_terminal_sink(Box::new(frame_write_recorder.clone()));
    let screen = Screen::with_graphics_support(
        terminal::PaintDriver::from_backend(
            terminal::TerminalOutputBackend::from_terminal_output(&frame_output),
            TEST_VIEWPORT_SIZE,
        ),
        frame_output,
        TEST_VIEWPORT_SIZE,
        terminal::GraphicsSupport::Unsupported,
        None,
        Arc::new(|| {}),
    );
    (screen, frame_write_recorder)
}

#[test]
fn a_toast_step_that_draws_the_shown_cells_writes_no_byte() {
    let (mut screen, frame_write_recorder) = build_recorded_screen();
    let mut client = build_test_client();
    let painted_frame = build_test_painted_frame();
    let active_tab_id = painted_frame.client_snapshot.active_tab_id;
    screen
        .draw_painted_frame(&mut client, Box::new(painted_frame))
        .expect("paint");
    post_one_row_notification(&mut client);
    let started_at = Instant::now();
    screen.refresh_at(&mut client, Some(active_tab_id), started_at);
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        started_at + Duration::from_millis(600),
    );
    frame_write_recorder.take_frame_writes();
    let shown_toast_paint = find_shown_toast_paint(&screen);

    // Two milliseconds on, the toast stands another thousandth along and in
    // the same column.
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        started_at + Duration::from_millis(602),
    );

    assert_ne!(find_shown_toast_paint(&screen), shown_toast_paint);
    assert_eq!(
        frame_write_recorder.take_frame_writes(),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_slide_draws_the_panes_its_placement_moved_over_the_others() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, initial_tab_snapshot, mut committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let moved_pane_id = initial_tab_snapshot.layout_area.pane_slots[0].pane_id;
    committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = Some(LastPanePlacement {
        command_id: CommandId::new(),
        source_pane_ids: vec![moved_pane_id],
    });
    let find_raised_pane_ids = |screen: &Screen<TestBackend>| {
        screen
            .shown_viewer_paint
            .as_ref()
            .expect("a frame is shown")
            .chrome
            .raised_pane_ids
            .clone()
    };

    commit_test_snapshot(&mut client, &mut screen, &committed_snapshot, started_at);
    assert_eq!(find_raised_pane_ids(&screen), [moved_pane_id]);
    screen
        .refresh_at(
            &mut client,
            Some(active_tab_id),
            started_at + SLIDE_DURATION,
        )
        .expect("the last step paints");
    assert_eq!(find_raised_pane_ids(&screen), Vec::<PaneId>::new());
}

#[test]
fn a_target_that_changes_each_frame_slides_from_what_the_screen_shows() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (_, initial_tab_snapshot, committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    let mut initial_snapshot = committed_snapshot.clone();
    initial_snapshot.session_snapshot.active_tab_snapshot = initial_tab_snapshot;

    for frame_index in 0..12_u32 {
        let mut next_snapshot = if frame_index % 2 == 0 {
            committed_snapshot.clone()
        } else {
            initial_snapshot.clone()
        };
        next_snapshot
            .session_snapshot
            .active_tab_snapshot
            .last_pane_placement = Some(build_last_pane_placement(CommandId::new()));
        let shown_tab_snapshot = screen.shown_tab_snapshot.clone().expect("a drawn tab");
        let frame_time = started_at + Duration::from_millis(10) * frame_index;

        commit_test_snapshot(&mut client, &mut screen, &next_snapshot, frame_time);

        let drawn_tab_snapshot = screen.shown_tab_snapshot.as_ref().expect("a drawn tab");
        assert_eq!(
            drawn_tab_snapshot.layout_area, shown_tab_snapshot.layout_area,
            "frame {frame_index} draws no jump"
        );
    }
}

#[test]
fn a_floating_slide_whose_pane_moves_goes_on_from_where_it_stands() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    let halfway_time = started_at + Duration::from_millis(80);
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, halfway_time);
    let drawn_slots = screen.shown_animated_floating_pane_slots.clone();
    let mut moved_snapshot = shown_snapshot.clone();
    moved_snapshot.session_snapshot.floating_pane_slots[0]
        .outer_rect
        .origin
        .column = 2;

    commit_test_snapshot(&mut client, &mut screen, &moved_snapshot, halfway_time);

    assert_eq!(screen.shown_animated_floating_pane_slots, drawn_slots);
    assert_eq!(
        screen.floating_pane_slide_animations[0].started_at,
        halfway_time
    );
}

#[test]
fn a_minimize_slide_whose_tray_opens_goes_on_to_the_tile_from_where_it_stands() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let floating_slot_pane_id = PaneId::new();
    let (shown_snapshot, minimized_snapshot) =
        build_minimized_pane_snapshots(floating_slot_pane_id);
    let started_at = Instant::now();
    commit_test_snapshot(&mut client, &mut screen, &shown_snapshot, started_at);
    let minimized_mouse_frame =
        commit_test_snapshot(&mut client, &mut screen, &minimized_snapshot, started_at);
    let active_tab_id = minimized_snapshot.client_snapshot.active_tab_id;
    let halfway_time = started_at + Duration::from_millis(80);
    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the slide draws");
    let drawn_slots = screen.shown_animated_floating_pane_slots.clone();
    client.apply_client_action(
        ClientActionKind::ToggleFloatingPaneTray,
        Some(&minimized_mouse_frame),
    );

    screen
        .refresh_at(&mut client, Some(active_tab_id), halfway_time)
        .expect("the open tray draws");

    assert_eq!(screen.shown_animated_floating_pane_slots, drawn_slots);
    // Tile 0 sits at pane-area (7, 1) 10x3.
    assert_eq!(
        screen.floating_pane_minimize_animations[0].to_outer_rect,
        koshi_test_support::fixtures::build_cell_rect(7, 1, 10, 3)
    );
}

#[test]
fn a_slide_wakes_once_per_frame_interval_at_each_frame_rate_and_not_after_it_ends() {
    let mut client = build_test_client();
    let mut screen = build_test_screen();
    let started_at = Instant::now();
    let (active_tab_id, _, mut committed_snapshot) =
        paint_initial_swapped_pane_frame(&mut client, &mut screen, started_at);
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(started_at, Duration::from_millis(1)),
        None,
        "no motion runs"
    );
    committed_snapshot
        .session_snapshot
        .active_tab_snapshot
        .last_pane_placement = Some(build_last_pane_placement(CommandId::new()));
    commit_test_snapshot(&mut client, &mut screen, &committed_snapshot, started_at);

    for frame_rate in [10, 30, 60, 120] {
        let frame_interval = compute_frame_interval(frame_rate);
        assert_eq!(
            screen.compute_next_placement_animation_wakeup_at(started_at, frame_interval),
            Some(frame_interval.min(SLIDE_DURATION)),
            "{frame_rate} frames per second"
        );
    }
    screen.refresh_at(
        &mut client,
        Some(active_tab_id),
        started_at + SLIDE_DURATION,
    );
    assert_eq!(
        screen.compute_next_placement_animation_wakeup_at(
            started_at + SLIDE_DURATION,
            Duration::from_millis(1)
        ),
        None
    );
}

/// A viewer whose screen shows the center that opened on the question whether
/// `desk` may act on this machine.
fn build_viewer_with_question_center() -> TestViewerWithoutLink {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.client.client_config.should_reduce_motion = true;
    assert!(viewer
        .client
        .post_remote_action_request_notification("desk", SystemTime::UNIX_EPOCH));
    viewer.client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&viewer.mouse_frame),
    );
    let active_tab_id = viewer.mouse_frame.client_snapshot.active_tab_id;
    viewer.mouse_frame = viewer
        .screen
        .refresh(&mut viewer.client, Some(active_tab_id))
        .expect("the frame with the center is drawn");
    viewer
}

#[test]
fn a_key_pressed_while_the_closed_center_is_drawn_reaches_no_pane() {
    let mut viewer = build_viewer_with_question_center();
    let client_id = viewer.client.get_client_id();
    let active_tab_id = viewer.mouse_frame.client_snapshot.active_tab_id;
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let build_press = |character| RuntimeEvent::KeyInput {
        client_id,
        key_input: crate::tests::build_key_input_for_chord(build_plain_chord(character)),
    };

    process_runtime_input_over_frame(
        &mut viewer.client,
        &mut uplink,
        Some(&viewer.mouse_frame),
        build_press('y'),
        Instant::now(),
    );
    let pressed_before_paint_at = Instant::now();
    process_runtime_input(
        &mut viewer.client,
        &mut uplink,
        build_press('y'),
        pressed_before_paint_at,
    );
    viewer
        .screen
        .refresh(&mut viewer.client, Some(active_tab_id));
    process_runtime_input(
        &mut viewer.client,
        &mut uplink,
        build_press('y'),
        pressed_before_paint_at,
    );
    process_runtime_input(
        &mut viewer.client,
        &mut uplink,
        build_press('a'),
        Instant::now(),
    );

    let keyboard_requests: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .filter(|request_kind| matches!(request_kind, IpcRequestKind::Keyboard { .. }))
        .collect();
    assert_eq!(
        keyboard_requests,
        vec![IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 0,
        }]
    );
}

#[test]
fn a_center_opened_and_answered_between_two_frames_holds_back_no_key() {
    let mut viewer = TestViewerWithoutLink::new();
    viewer.client.client_config.should_reduce_motion = true;
    let client_id = viewer.client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    assert!(viewer
        .client
        .post_remote_action_request_notification("desk", SystemTime::UNIX_EPOCH));
    viewer.client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&viewer.mouse_frame),
    );

    for character in ['n', 'a'] {
        process_runtime_input(
            &mut viewer.client,
            &mut uplink,
            RuntimeEvent::KeyInput {
                client_id,
                key_input: crate::tests::build_key_input_for_chord(build_plain_chord(character)),
            },
            Instant::now(),
        );
    }

    let keyboard_requests: Vec<IpcRequestKind> = request_receiver
        .try_iter()
        .map(|sent_request| sent_request.request_kind)
        .filter(|request_kind| matches!(request_kind, IpcRequestKind::Keyboard { .. }))
        .collect();
    assert_eq!(
        keyboard_requests,
        vec![IpcRequestKind::Keyboard {
            key_inputs: vec![crate::tests::build_key_input_for_chord(build_plain_chord(
                'a'
            ))],
            painted_input_pane_moved_by_others_count: 0,
        }]
    );
}

#[test]
fn a_center_whose_frame_failed_to_draw_holds_back_no_key() {
    let mut viewer = TestViewerWithoutLink::new();
    let active_tab_id = viewer.mouse_frame.client_snapshot.active_tab_id;
    assert!(viewer
        .client
        .post_remote_action_request_notification("desk", SystemTime::UNIX_EPOCH));
    viewer.client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&viewer.mouse_frame),
    );
    let mut failing_screen = build_failing_screen();
    failing_screen.paint_driver.backend.should_fail_draw = true;
    assert!(failing_screen
        .draw_snapshot(
            &mut viewer.client,
            build_render_snapshot_from_mouse_frame(&viewer.mouse_frame),
        )
        .is_none());
    assert!(failing_screen
        .refresh(&mut viewer.client, Some(active_tab_id))
        .is_none());

    viewer.client.remove_remote_action_request_notification();

    assert!(!viewer.client.is_key_for_closed_center(Instant::now()));
}

#[test]
fn a_lost_link_holds_back_the_key_of_the_closed_center_and_keeps_the_next_one() {
    let mut viewer = build_viewer_with_question_center();
    let client_id = viewer.client.get_client_id();
    let pressed_at = Instant::now();
    let leftover_events = vec![viewer.build_key_press_event(build_plain_chord('y'))];
    viewer.queue_incoming_event(build_input_incoming(
        RuntimeEvent::KeyInput {
            client_id,
            key_input: crate::tests::build_key_input_for_chord(build_plain_chord('a')),
        },
        pressed_at + Duration::from_secs(60),
    ));
    let (joined_answer, _session_connection) = build_joined_answer(client_id);
    viewer.queue_incoming_event(joined_answer);
    let (attempt_rejoin, _attempt_start_receiver, _attempt_release_sender) =
        build_blocked_attempt();

    let stretch_result =
        viewer.run_without_link(LinkRecovery::RestartRejoin, leftover_events, attempt_rejoin);

    let Ok((_joined_session, held_inputs)) = stretch_result else {
        panic!("the queued join ends the stretch");
    };
    let [HeldInput::Keyboard { key_inputs, .. }] = held_inputs.as_slice() else {
        panic!("one run of keys is held, not {held_inputs:?}");
    };
    assert_eq!(
        key_inputs,
        &vec![crate::tests::build_key_input_for_chord(build_plain_chord(
            'a'
        ))]
    );
}

/// The text of the bottom row `screen` drew last: its hint bar.
fn find_drawn_hint_bar_text(screen: &Screen<TestBackend>) -> String {
    let screen_buffer = screen.paint_driver.backend.buffer();
    let column_count = screen_buffer.area.width as usize;
    screen_buffer
        .content()
        .chunks(column_count)
        .next_back()
        .expect("a drawn frame has at least one row")
        .iter()
        .map(|buffer_cell| buffer_cell.symbol())
        .collect::<String>()
}

#[test]
fn the_hint_bar_names_the_undo_key_only_while_a_clear_can_be_undone() {
    let mut viewer = build_viewer_with_question_center();
    let active_tab_id = viewer.mouse_frame.client_snapshot.active_tab_id;
    viewer.client.post_core_notification(
        NotificationSeverity::Info,
        "entry 0",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );
    viewer
        .screen
        .refresh(&mut viewer.client, Some(active_tab_id));

    viewer.client.apply_client_action(
        ClientActionKind::ClearNotifications,
        Some(&viewer.mouse_frame),
    );
    viewer
        .screen
        .refresh(&mut viewer.client, Some(active_tab_id));
    assert!(find_drawn_hint_bar_text(&viewer.screen).contains("Undo Clear"));

    viewer.client.apply_client_action(
        ClientActionKind::UndoNotificationClear,
        Some(&viewer.mouse_frame),
    );
    viewer
        .screen
        .refresh(&mut viewer.client, Some(active_tab_id));
    assert!(!find_drawn_hint_bar_text(&viewer.screen).contains("Undo Clear"));
}

#[test]
fn a_session_frame_without_the_closed_center_lets_the_next_key_through() {
    let mut viewer = build_viewer_with_question_center();
    viewer.client.remove_remote_action_request_notification();
    viewer.client.close_notification_center_without_questions();

    let render_snapshot = build_render_snapshot_from_mouse_frame(&viewer.mouse_frame);
    viewer
        .screen
        .draw_snapshot(&mut viewer.client, render_snapshot);

    assert!(!viewer.client.is_key_for_closed_center(Instant::now()));
}

#[test]
fn a_resized_terminal_holds_back_no_key_for_a_center_it_no_longer_shows() {
    let mut viewer = build_viewer_with_question_center();
    let active_tab_id = viewer.mouse_frame.client_snapshot.active_tab_id;
    viewer.client.set_viewport_size(Size {
        column_count: 90,
        row_count: 30,
    });
    viewer.client.remove_remote_action_request_notification();

    viewer
        .screen
        .refresh(&mut viewer.client, Some(active_tab_id));

    assert!(!viewer.client.is_key_for_closed_center(Instant::now()));
}

#[test]
fn a_painted_notification_center_counts_as_drawn_from_the_end_of_its_paint() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.open_notification_center(Some(&mouse_frame));
    let mut screen = build_test_screen();
    screen.pending_snapshot = Some(crate::mouse::tests::build_render_snapshot_from_mouse_frame(
        &mouse_frame,
    ));
    let frame_prepared_at = Instant::now() - Duration::from_secs(60);
    let paint_started_at = Instant::now();

    screen
        .commit_pending_snapshot(&mut client, frame_prepared_at)
        .expect("the frame paints");

    let steady_center_placement = client
        .steady_center_placement
        .as_ref()
        .expect("the painted frame draws the center");
    assert!(
        steady_center_placement.drawn_since >= paint_started_at,
        "the center counts as drawn from {:?} after the paint started",
        paint_started_at.checked_duration_since(steady_center_placement.drawn_since)
    );
}
