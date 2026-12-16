//! Server-level integration: the pieces the event loop wires together across
//! the runtime submodules. A spawned pane's output wakes the inbox and reaches
//! the pane's grid in one turn, the pane reports active, and the graceful quit
//! teardown group-kills it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::runtime::pty_inbox::InboxSink;
use koshi_client::mouse::MouseAction;
use koshi_client::Client as ViewerClient;
use koshi_core::command::{Command, CommandEnvelope, CommandResult, CommandSource};
use koshi_core::constant::GRACEFUL_TIMEOUT_DURATION;
use koshi_core::geometry::Size;
use koshi_core::ids::{ClientId, CommandId, PaneId};
use koshi_core::mouse::MouseInput;
use koshi_core::process::{KillPolicy, PtySize, SpawnSpec};
use koshi_observability::cleanup::TerminalCleanupGuard;
use koshi_pty::backend::state::PtyBackend;
use koshi_test_support::fake_pty::FakePtyBackend;

use koshi_renderer::snapshot::{CommittedRegions, DrawnNotifications, MouseFrame, RenderSnapshot};

use crate::server::Server;

/// The mouse frame `viewer` paints for `render_snapshot`: the compiled-in
/// region solve for its client's viewport, at input revision `0`, and the
/// chrome `viewer` builds for the frame's active tab.
pub(crate) fn build_mouse_frame(
    render_snapshot: RenderSnapshot,
    viewer: &ViewerClient,
) -> MouseFrame {
    let committed_regions =
        CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0);
    let viewer_chrome = viewer.build_viewer_chrome(
        render_snapshot.client_snapshot.active_tab_id,
        &committed_regions,
    );
    MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    )
}

/// The viewer half for `client_id` on an 80x24 viewport, on the stock
/// settings.
pub(crate) fn build_viewer(client_id: ClientId) -> ViewerClient {
    ViewerClient::from_client_id_and_viewport_size(
        client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        TerminalCleanupGuard::new(),
    )
}

/// One mouse event at `event_time`, the way the running binary delivers it:
/// the viewer applies the frame the session composes for it and drops the
/// gestures that frame ended, decides what the event means against that
/// frame, finds the pointer hover at the event's cell, and only what it
/// decided reaches the session.
pub(crate) fn dispatch_mouse_input_at_time(
    server: &mut Server,
    viewer: &mut ViewerClient,
    mouse_input: MouseInput,
    event_time: Instant,
) {
    let render_snapshot = server
        .build_snapshot(viewer.get_client_id())
        .expect("render snapshot");
    viewer.apply_render_snapshot(&render_snapshot);
    let mouse_frame = build_mouse_frame(render_snapshot, viewer);
    viewer.drop_gestures_the_frame_ended(&mouse_frame);
    let mouse_actions = viewer.handle_mouse(mouse_input, &mouse_frame, event_time);
    viewer.update_pointer_hover(mouse_input, &mouse_frame);
    apply_mouse_actions(server, viewer, &mouse_frame, mouse_actions);
}

/// Runs every action the viewer decided, in order, the way the binary's loop
/// does. The actions `note_scroll_applied` returns after a scroll join the end
/// of the queue.
pub(crate) fn apply_mouse_actions(
    server: &mut Server,
    viewer: &mut ViewerClient,
    mouse_frame: &MouseFrame,
    mouse_actions: Vec<MouseAction>,
) {
    let client_id = viewer.get_client_id();
    let mut mouse_action_queue: VecDeque<MouseAction> = mouse_actions.into();
    while let Some(mouse_action) = mouse_action_queue.pop_front() {
        match mouse_action {
            MouseAction::Scroll {
                pane_id,
                is_scrolling_up,
                scroll_line_count,
            } => {
                let view_top_row_index =
                    server.scroll_pane_view(client_id, pane_id, is_scrolling_up, scroll_line_count);
                mouse_action_queue.extend(viewer.note_scroll_applied(
                    pane_id,
                    view_top_row_index,
                    mouse_frame,
                ));
            }
            MouseAction::Forward {
                pane_id,
                mouse_kind,
                modifier_flags,
                pane_local_cell,
            } => {
                server.forward_mouse_to_pane_with_input_sequence(
                    client_id,
                    pane_id,
                    mouse_kind,
                    modifier_flags,
                    pane_local_cell,
                    None,
                );
            }
            MouseAction::AlternateScrollArrows {
                pane_id,
                is_scrolling_up,
                arrow_count,
            } => {
                server.write_alternate_scroll_arrows_with_input_sequence(
                    client_id,
                    pane_id,
                    is_scrolling_up,
                    arrow_count,
                    None,
                );
            }
            MouseAction::Resize {
                pane_id,
                border_side,
                resize_step,
                requested_cell_count,
            } => {
                let applied_cell_count = server.drag_resize(
                    client_id,
                    pane_id,
                    border_side,
                    resize_step,
                    requested_cell_count,
                );
                viewer.note_resize_applied(pane_id, border_side, resize_step, applied_cell_count);
            }
            MouseAction::Command(command) => {
                let command_envelope = CommandEnvelope::from_parts(
                    CommandId::new(),
                    CommandSource::from_mouse(client_id),
                    *command,
                );
                let _ = server.submit_command(command_envelope);
            }
            MouseAction::MoveFloatingPane {
                command_id,
                command_args,
            } => {
                let command_envelope = CommandEnvelope::from_parts(
                    command_id,
                    CommandSource::from_mouse(client_id),
                    Command::MoveFloatingPane(command_args),
                );
                if let CommandResult::Rejected { reason, help, .. } =
                    server.submit_command(command_envelope)
                {
                    server.send_command_rejection(client_id, command_id, None, reason, help);
                }
            }
        }
    }
}

const TEST_PANE_SIZE: PtySize = PtySize {
    column_count: 80,
    row_count: 24,
};
const SERVER_TEST_DEADLINE_DURATION: Duration = Duration::from_secs(5);

#[test]
fn a_spawned_pane_forwards_output_reports_active_and_is_killed_on_graceful_shutdown() {
    let (runtime_event_sender, runtime_event_receiver) = mpsc::channel();
    let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender),
    )));
    let pty_backend: Arc<dyn PtyBackend> = fake_pty_backend.clone();
    let mut server =
        Server::from_runtime_parts(pty_backend, runtime_event_receiver, Arc::default());

    assert!(!server.has_active_panes(), "a fresh server parks no pane");

    let pane_id = PaneId::new();
    fake_pty_backend
        .spawn_pane(
            pane_id,
            SpawnSpec::build_default_shell(None, BTreeMap::new()),
            TEST_PANE_SIZE,
        )
        .expect("spawn");
    server.park_pane_pty(pane_id, TEST_PANE_SIZE);

    fake_pty_backend
        .push_output(pane_id, b"hi".to_vec())
        .expect("push");
    let readable_event = server
        .get_inbox_receiver()
        .recv_timeout(SERVER_TEST_DEADLINE_DURATION)
        .expect("the queue wakes the inbox");
    assert!(server.handle_runtime_event(readable_event).is_continue());
    assert_eq!(
        server.serve_output_turn(),
        None,
        "one turn takes the whole chunk"
    );
    let active_grid = server.list_terminal_engines()[&pane_id]
        .get_terminal_state()
        .get_active_grid();
    assert_eq!(
        [0, 1].map(|column_index| active_grid
            .get_cell(0, column_index)
            .expect("cell in bounds")
            .get_character()),
        ['h', 'i']
    );

    assert!(server.has_active_panes());

    server.shutdown();

    assert_eq!(
        fake_pty_backend
            .list_pane_kill_policies(pane_id)
            .expect("pane"),
        vec![KillPolicy::GracefulTree {
            timeout_duration: GRACEFUL_TIMEOUT_DURATION,
        }]
    );
}
