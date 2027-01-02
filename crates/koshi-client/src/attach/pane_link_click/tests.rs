//! Tests for a Ctrl+click on a link, a file or a folder: which press asks the
//! session, which events end the wait, what each answer does with the click, and
//! the text of a target that did not open.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Mutex;
use std::thread;

use koshi_core::geometry::Point;
use koshi_core::ids::{ClientId, SessionId};
use koshi_core::key::BindingModifierFlags;
use koshi_core::mouse::{MouseButton, MouseTracking, ScrollDirection};
use koshi_core::notification::NotificationQueueOwner;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::{
    ConnectionToken, IpcRequest, ViewerConsent, ViewerOpenOptions, ViewerOpenOutcome,
    ViewerOpenTarget, WireMouseAction,
};
use koshi_link::remote_client::SavedServerHandle;
use koshi_renderer::snapshot::{MouseFrame, MousePane, PaneSnapshot, RenderSnapshot};
use koshi_test_support::fixtures::build_fixed_epoch_notification_queue;
use ratatui::backend::TestBackend;

use super::clicked_text::tests::build_printed_grid_view;
use super::*;
use crate::attach::clipboard_read_request::tests::refuse_every_host_read;
use crate::attach::tests::{
    build_input_incoming, build_joined_answer, build_plain_chord, build_saved_remote_home,
    build_session_event_incoming, build_test_screen, build_test_uplink, commit_test_snapshot,
    TEXT_ONLY_ATTACH_SETTINGS,
};
use crate::attach::viewer_open_request::ViewerOpenTargetOpener;
use crate::attach::{
    build_incoming_channel, handle_terminal_input_event, run_attachment_with_host_tools, terminal,
    AttachmentEnding, Incoming, Screen, UplinkWriter, MAX_INCOMING_EVENT_COUNT_PER_PASS,
};
use crate::mouse::tests::{
    build_mouse_frame, build_plain_mouse_pane, build_render_snapshot_from_mouse_frame,
    get_content_cell,
};
use crate::mouse::MouseAction;
use crate::terminal::TerminalInput;
use crate::tests::{build_input_read_stamp, build_key_input_for_chord, build_test_client};
use crate::viewer_opener::{ClickedTargetFacts, ViewerOpenAttempt};
use std::path::PathBuf;

/// The longest a test waits for a request of the loop. It is shorter than
/// [`LINK_ANSWER_WAIT_DURATION`], so no wait here sees the end of that time.
const REQUEST_WAIT_LIMIT: Duration = Duration::from_secs(4);

/// The absolute row of the top row of every pane here.
const VIEW_TOP_ROW_INDEX: u64 = 940;

/// What the focused pane shows. The link click is on the `r` of `src`.
const SHOWN_SOURCE_TEXT: &str = "\r\nsrc/main.rs:42: error";

/// A terminal attached with a whole-machine grant that shows two panes whose
/// programs read the mouse. The first pane is focused.
struct LinkClickTest {
    client: Client,
    uplink: Uplink,
    request_receiver: Receiver<IpcRequest>,
    mouse_frame: MouseFrame,
    /// The terminal's screen after it painted that frame.
    screen: Screen<TestBackend>,
    pending_mouse_actions: Vec<MouseAction>,
}

/// The frame of `mouse_frame` whose focused pane shows `shown_text`.
fn build_shown_snapshot(mouse_frame: &MouseFrame, shown_text: &str) -> RenderSnapshot {
    let mut render_snapshot = build_render_snapshot_from_mouse_frame(mouse_frame);
    render_snapshot.pane_snapshots = mouse_frame
        .mouse_panes
        .iter()
        .map(|mouse_pane| PaneSnapshot {
            mouse_tracking: mouse_pane.mouse_tracking,
            view_top_row_index: mouse_pane.view_top_row_index,
            ..PaneSnapshot::from_empty_pane(mouse_pane.pane_id)
        })
        .collect();
    render_snapshot.pane_snapshots[0].terminal_grid_view =
        Some(build_printed_grid_view(shown_text));
    render_snapshot
}

impl LinkClickTest {
    fn new() -> Self {
        Self::from_shown_text(SHOWN_SOURCE_TEXT)
    }

    /// The terminal whose focused pane shows `shown_text`.
    fn from_shown_text(shown_text: &str) -> Self {
        let build_reporting_pane = || MousePane {
            view_top_row_index: VIEW_TOP_ROW_INDEX,
            mouse_tracking: MouseTracking::AnyMotion,
            ..build_plain_mouse_pane(PaneId::new())
        };
        let mouse_panes = [build_reporting_pane(), build_reporting_pane()];
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        uplink.can_find_pane_links = true;
        let mouse_frame = build_mouse_frame(&mouse_panes, Some(mouse_panes[0].pane_id));
        let mut link_click_test = LinkClickTest {
            client: build_test_client(),
            uplink,
            request_receiver,
            screen: build_test_screen(),
            mouse_frame,
            pending_mouse_actions: Vec::new(),
        };
        link_click_test.paint_text(shown_text);
        link_click_test
    }

    /// Paint a frame whose focused pane shows `shown_text`.
    fn paint_text(&mut self, shown_text: &str) {
        let render_snapshot = build_shown_snapshot(&self.mouse_frame, shown_text);
        self.mouse_frame = commit_test_snapshot(
            &mut self.client,
            &mut self.screen,
            &render_snapshot,
            Instant::now(),
        );
    }

    fn get_focused_pane_id(&self) -> PaneId {
        self.mouse_frame.mouse_panes[0].pane_id
    }

    /// A left press with Ctrl on a cell of the focused pane: row 1, column 1.
    fn build_link_click(&self) -> MouseInput {
        MouseInput {
            mouse_kind: MouseKind::Press(MouseButton::Left),
            position: get_content_cell(&self.mouse_frame, 0),
            modifier_flags: BindingModifierFlags::CTRL,
        }
    }

    fn handle_event(&mut self, runtime_event: RuntimeEvent) {
        let _ = handle_terminal_input_event(
            &mut self.client,
            &mut self.uplink,
            &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
            Some(&self.mouse_frame),
            self.screen.find_shown_frame(),
            TerminalInput {
                runtime_events: vec![runtime_event],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut self.pending_mouse_actions,
        );
    }

    fn handle_mouse(&mut self, mouse_input: MouseInput) {
        let client_id = self.client.get_client_id();
        self.handle_event(RuntimeEvent::MouseInput {
            client_id,
            mouse_input,
        });
    }

    /// The requests sent since the last call, oldest first.
    fn take_sent_request_kinds(&self) -> Vec<IpcRequestKind> {
        self.request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect()
    }

    /// The report of the link click's press to the program.
    fn build_forwarded_press(&self) -> WireMouseAction {
        build_forwarded_click_part(
            self.get_focused_pane_id(),
            MouseKind::Press(MouseButton::Left),
        )
    }
}

/// The report of `mouse_kind` with Ctrl, at the cell of the link click, to the
/// program in `pane_id`.
fn build_forwarded_click_part(pane_id: PaneId, mouse_kind: MouseKind) -> WireMouseAction {
    WireMouseAction::Forward {
        pane_id,
        mouse_kind,
        modifier_flags: BindingModifierFlags::CTRL,
        pane_local_cell: Point { column: 1, row: 1 },
    }
}

fn build_key_event(client: &Client, key_event_kind: KeyEventKind) -> RuntimeEvent {
    let mut key_input = build_key_input_for_chord(build_plain_chord('a'));
    key_input.key_event_kind = key_event_kind;
    RuntimeEvent::KeyInput {
        client_id: client.get_client_id(),
        key_input,
    }
}

fn build_source_file_link() -> PaneLink {
    PaneLink::SessionPath {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "main.rs".to_string(),
        ],
        file_uri: "file://desk/home/user/main.rs".to_string(),
        path_kind: SessionPathKind::File,
        location: None,
        link_text: "src/main.rs".to_string(),
    }
}

/// The clicked target that [`build_source_file_link`] gives for a click in
/// `pane_id`.
fn build_source_clicked_target(pane_id: PaneId, is_named_on_screen: bool) -> ClickedTarget {
    ClickedTarget {
        pane_id,
        open_target: ViewerOpenTarget::File {
            path_names: vec![
                "home".to_string(),
                "user".to_string(),
                "main.rs".to_string(),
            ],
        },
        facts: ClickedTargetFacts {
            server_reference: "desk".to_string(),
            is_named_on_screen,
            session_path: Some("/home/user/main.rs".to_string()),
            session_os_family: OsFamily::Posix,
        },
    }
}

/// The target that the answer `pane_link` to `request_id` opens, or `None` for
/// an answer that opens nothing.
fn take_clicked_target(
    uplink: &mut Uplink,
    request_id: u64,
    pane_link: PaneLink,
) -> Option<ClickedTarget> {
    match uplink.take_click_answer(request_id, pane_link, "desk") {
        Some(ClickAnswer::Open(clicked_target)) => Some(clicked_target),
        Some(ClickAnswer::NothingThere(_)) | None => None,
    }
}

#[test]
fn a_ctrl_click_asks_for_the_absolute_row_and_holds_its_own_actions() {
    let mut link_click_test = LinkClickTest::new();
    let earlier_scroll = MouseAction::Scroll {
        pane_id: link_click_test.get_focused_pane_id(),
        is_scrolling_up: true,
        scroll_line_count: 3,
    };
    link_click_test.pending_mouse_actions.push(earlier_scroll);

    link_click_test.handle_mouse(link_click_test.build_link_click());

    assert_eq!(
        link_click_test.take_sent_request_kinds(),
        vec![
            IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                pane_id: link_click_test.get_focused_pane_id(),
                is_scrolling_up: true,
                scroll_line_count: 3,
            }]),
            IpcRequestKind::FindPaneLink {
                pane_id: link_click_test.get_focused_pane_id(),
                line_index: VIEW_TOP_ROW_INDEX + 1,
                column_index: 1,
            },
        ],
        "the actions before the click go up first"
    );
    assert_eq!(link_click_test.pending_mouse_actions.len(), 1);
    assert!(link_click_test.uplink.waiting_link_click.is_some());
}

#[test]
fn a_press_that_is_no_link_click_asks_nothing() {
    let changed_click = |change: fn(&mut MouseInput, &MouseFrame)| {
        let link_click_test = LinkClickTest::new();
        let mut mouse_input = link_click_test.build_link_click();
        change(&mut mouse_input, &link_click_test.mouse_frame);
        (link_click_test, mouse_input)
    };
    let mut cases = vec![
        changed_click(|mouse_input, _| mouse_input.modifier_flags = BindingModifierFlags::NONE),
        changed_click(|mouse_input, _| {
            mouse_input.modifier_flags =
                BindingModifierFlags::CTRL.union(BindingModifierFlags::SHIFT);
        }),
        changed_click(|mouse_input, _| {
            mouse_input.modifier_flags =
                BindingModifierFlags::CTRL.union(BindingModifierFlags::ALT);
        }),
        changed_click(|mouse_input, _| {
            mouse_input.mouse_kind = MouseKind::Press(MouseButton::Right);
        }),
        changed_click(|mouse_input, mouse_frame| {
            mouse_input.position = get_content_cell(mouse_frame, 1);
        }),
        // The left border of the focused pane.
        changed_click(|mouse_input, _| mouse_input.position.column = 0),
    ];
    let mut local_test = changed_click(|_, _| {});
    local_test.0.uplink.can_find_pane_links = false;
    cases.push(local_test);
    let mut held_button_test = changed_click(|_, _| {});
    let right_press = MouseInput {
        mouse_kind: MouseKind::Press(MouseButton::Right),
        modifier_flags: BindingModifierFlags::NONE,
        ..held_button_test.1
    };
    held_button_test.0.handle_mouse(right_press);
    cases.push(held_button_test);

    for (mut link_click_test, mouse_input) in cases {
        link_click_test.handle_mouse(mouse_input);
        assert_eq!(
            link_click_test.take_sent_request_kinds(),
            Vec::new(),
            "{mouse_input:?}"
        );
        assert!(link_click_test.uplink.waiting_link_click.is_none());
    }
}

#[test]
fn a_mouse_event_that_makes_no_plain_click_sends_the_held_click() {
    let link_click = LinkClickTest::new().build_link_click();
    let next_cell = Point {
        column: link_click.position.column + 1,
        ..link_click.position
    };
    for ending_mouse_input in [
        MouseInput {
            modifier_flags: BindingModifierFlags::NONE,
            ..link_click
        },
        MouseInput {
            position: next_cell,
            ..link_click
        },
        MouseInput {
            mouse_kind: MouseKind::Press(MouseButton::Right),
            ..link_click
        },
        MouseInput {
            mouse_kind: MouseKind::Scroll(ScrollDirection::Up),
            ..link_click
        },
        MouseInput {
            mouse_kind: MouseKind::Drag(MouseButton::Left),
            position: next_cell,
            ..link_click
        },
        MouseInput {
            mouse_kind: MouseKind::Release(MouseButton::Left),
            position: next_cell,
            ..link_click
        },
    ] {
        let mut link_click_test = LinkClickTest::new();
        link_click_test.handle_mouse(link_click);
        link_click_test.take_sent_request_kinds();

        link_click_test.handle_mouse(ending_mouse_input);

        assert_eq!(
            link_click_test.take_sent_request_kinds().first(),
            Some(&IpcRequestKind::Mouse(vec![
                link_click_test.build_forwarded_press()
            ])),
            "{ending_mouse_input:?}"
        );
    }
}

#[test]
fn the_rest_of_the_click_and_a_key_release_keep_the_wait() {
    let mut link_click_test = LinkClickTest::new();
    let link_click = link_click_test.build_link_click();
    link_click_test.handle_mouse(link_click);
    link_click_test.take_sent_request_kinds();

    for mouse_kind in [
        MouseKind::Drag(MouseButton::Left),
        MouseKind::Release(MouseButton::Left),
        MouseKind::Motion,
    ] {
        link_click_test.handle_mouse(MouseInput {
            mouse_kind,
            ..link_click
        });
        assert_eq!(
            link_click_test.take_sent_request_kinds(),
            Vec::new(),
            "{mouse_kind:?}"
        );
        assert!(link_click_test.uplink.waiting_link_click.is_some());
    }

    link_click_test.handle_event(build_key_event(
        &link_click_test.client,
        KeyEventKind::Release,
    ));
    assert!(
        !link_click_test
            .take_sent_request_kinds()
            .iter()
            .any(|request_kind| matches!(request_kind, IpcRequestKind::Mouse(_))),
        "a key release sends no held click"
    );
    assert!(link_click_test.uplink.waiting_link_click.is_some());
}

/// The first click goes to the program, and its late answer opens nothing.
#[test]
fn a_second_ctrl_click_on_the_same_cell_sends_the_first_and_asks_by_itself() {
    let mut link_click_test = LinkClickTest::new();
    let link_click = link_click_test.build_link_click();
    link_click_test.handle_mouse(link_click);
    let first_request_id = link_click_test
        .request_receiver
        .try_recv()
        .expect("the first link lookup")
        .request_id;
    link_click_test.handle_mouse(MouseInput {
        mouse_kind: MouseKind::Release(MouseButton::Left),
        ..link_click
    });

    link_click_test.handle_mouse(link_click);

    let sent_requests: Vec<IpcRequest> = link_click_test.request_receiver.try_iter().collect();
    assert_eq!(sent_requests.len(), 2);
    assert_eq!(
        sent_requests[0].request_kind,
        IpcRequestKind::Mouse(vec![
            link_click_test.build_forwarded_press(),
            build_forwarded_click_part(
                link_click_test.get_focused_pane_id(),
                MouseKind::Release(MouseButton::Left),
            ),
        ])
    );
    assert!(matches!(
        sent_requests[1].request_kind,
        IpcRequestKind::FindPaneLink { .. }
    ));
    let focused_pane_id = link_click_test.get_focused_pane_id();
    let uplink = &mut link_click_test.uplink;
    assert_eq!(
        take_clicked_target(uplink, first_request_id, build_source_file_link()),
        None
    );
    assert_eq!(
        take_clicked_target(
            uplink,
            sent_requests[1].request_id,
            build_source_file_link()
        ),
        Some(build_source_clicked_target(focused_pane_id, true))
    );
}

#[test]
fn a_key_press_and_a_paste_go_up_after_the_held_click() {
    let client_id = build_test_client().get_client_id();
    for runtime_event in [
        build_key_event(&build_test_client(), KeyEventKind::Press),
        RuntimeEvent::HostPaste {
            client_id,
            pasted_text: "ls".to_string(),
        },
    ] {
        let mut link_click_test = LinkClickTest::new();
        link_click_test.handle_mouse(link_click_test.build_link_click());
        link_click_test.take_sent_request_kinds();

        link_click_test.handle_event(runtime_event);

        let sent_request_kinds = link_click_test.take_sent_request_kinds();
        assert_eq!(
            sent_request_kinds[0],
            IpcRequestKind::Mouse(vec![link_click_test.build_forwarded_press()])
        );
        assert!(
            matches!(
                sent_request_kinds[1],
                IpcRequestKind::Keyboard { .. } | IpcRequestKind::Paste { .. }
            ),
            "{sent_request_kinds:?}"
        );
        assert_eq!(sent_request_kinds.len(), 2);
        assert!(link_click_test.uplink.waiting_link_click.is_none());
    }
}

#[test]
fn only_the_answer_to_the_waiting_lookup_gives_the_file_and_ends_the_wait() {
    let mut link_click_test = LinkClickTest::new();
    link_click_test.handle_mouse(link_click_test.build_link_click());
    let request_id = link_click_test
        .request_receiver
        .try_recv()
        .expect("the link lookup")
        .request_id;
    let focused_pane_id = link_click_test.get_focused_pane_id();
    let uplink = &mut link_click_test.uplink;

    assert_eq!(
        take_clicked_target(uplink, request_id + 1, build_source_file_link()),
        None
    );
    assert!(uplink.waiting_link_click.is_some());
    assert_eq!(
        take_clicked_target(uplink, request_id, build_source_file_link()),
        Some(build_source_clicked_target(focused_pane_id, true))
    );
    assert!(uplink.waiting_link_click.is_none());
    assert_eq!(
        take_clicked_target(uplink, request_id, build_source_file_link()),
        None,
        "a second answer to one lookup opens nothing"
    );
}

#[test]
fn a_file_is_shown_only_by_the_text_of_the_frame_that_was_clicked() {
    let build_file_link = |file_name: &str, link_text: &str| PaneLink::SessionPath {
        path_names: vec!["tmp".to_string(), file_name.to_string()],
        file_uri: format!("file://desk/tmp/{file_name}"),
        path_kind: SessionPathKind::File,
        location: None,
        link_text: link_text.to_string(),
    };
    for (shown_text, pane_link, is_name_shown) in [
        (
            "\r\n/tmp/report.pdf",
            build_file_link("report.pdf", "/tmp/report.pdf"),
            true,
        ),
        // The row changed before the session read it.
        (
            "\r\n/tmp/report.pdf",
            build_file_link("run.sh", "/tmp/run.sh"),
            false,
        ),
        // The session says that the clicked text names another file.
        (
            "\r\n/tmp/report.pdf",
            build_file_link("run.sh", "/tmp/report.pdf"),
            false,
        ),
        // The row now names a file of the same name in another folder.
        (
            "\r\n/tmp/report.pdf",
            build_file_link("report.pdf", "/old/report.pdf"),
            false,
        ),
        ("", build_file_link("report.pdf", "/tmp/report.pdf"), false),
    ] {
        let mut link_click_test = LinkClickTest::from_shown_text(shown_text);
        link_click_test.handle_mouse(link_click_test.build_link_click());
        // A frame painted after the click changes nothing.
        link_click_test.paint_text("\r\n/tmp/run.sh");
        let request_id = link_click_test
            .request_receiver
            .try_recv()
            .expect("the link lookup")
            .request_id;

        let clicked_target =
            take_clicked_target(&mut link_click_test.uplink, request_id, pane_link.clone())
                .expect("the answer names a file");
        assert_eq!(
            clicked_target.facts.is_named_on_screen, is_name_shown,
            "{pane_link:?} for {shown_text:?}"
        );
    }
}

#[test]
fn the_system_of_the_connection_says_how_the_clicked_text_reads() {
    for (session_os_family, file_uri, is_name_shown) in [
        // The answer says a Windows path, and the session runs on Linux.
        (OsFamily::Posix, "file://desk/C:/x/report.pdf", false),
        (OsFamily::Posix, "file://desk/x/report.pdf", false),
        (OsFamily::Windows, "file://desk/C:/x/report.pdf", true),
        (OsFamily::Windows, "file://desk/x/report.pdf", true),
    ] {
        let mut link_click_test = LinkClickTest::from_shown_text("\r\nread\\report.pdf");
        link_click_test.uplink.session_os_family = session_os_family;
        link_click_test.handle_mouse(link_click_test.build_link_click());
        let request_id = link_click_test
            .request_receiver
            .try_recv()
            .expect("the link lookup")
            .request_id;
        let clicked_target = take_clicked_target(
            &mut link_click_test.uplink,
            request_id,
            PaneLink::SessionPath {
                path_names: vec!["C".to_string(), "x".to_string(), "report.pdf".to_string()],
                file_uri: file_uri.to_string(),
                path_kind: SessionPathKind::File,
                location: None,
                link_text: "read\\report.pdf".to_string(),
            },
        )
        .expect("the answer names a file");
        assert_eq!(
            clicked_target.facts.is_named_on_screen, is_name_shown,
            "{file_uri} from a session on {session_os_family:?}"
        );
    }
}

#[test]
fn a_click_with_no_painted_frame_shows_no_file() {
    let mut link_click_test = LinkClickTest::new();
    let link_click = link_click_test.build_link_click();
    let pane_id = link_click_test.get_focused_pane_id();
    link_click_test.uplink.send_link_click(
        pane_id,
        GridPosition {
            row_index: 0,
            column_index: 0,
        },
        None,
        false,
        link_click.position,
        Instant::now(),
    );
    let request_id = link_click_test
        .request_receiver
        .try_recv()
        .expect("the link lookup")
        .request_id;
    assert_eq!(
        take_clicked_target(
            &mut link_click_test.uplink,
            request_id,
            build_source_file_link()
        ),
        Some(build_source_clicked_target(pane_id, false))
    );
}

#[test]
fn the_wait_ends_five_seconds_after_the_press_and_with_the_connection() {
    let mut link_click_test = LinkClickTest::new();
    let link_click = link_click_test.build_link_click();
    let pane_id = link_click_test.get_focused_pane_id();
    let grid_position = GridPosition {
        row_index: 0,
        column_index: 0,
    };
    let pressed_at = Instant::now();
    let uplink = &mut link_click_test.uplink;
    assert_eq!(uplink.compute_next_link_click_wakeup(pressed_at), None);

    uplink.send_link_click(
        pane_id,
        grid_position,
        None,
        false,
        link_click.position,
        pressed_at,
    );
    assert_eq!(
        uplink.compute_next_link_click_wakeup(pressed_at),
        Some(LINK_ANSWER_WAIT_DURATION)
    );
    uplink.expire_link_click(pressed_at + LINK_ANSWER_WAIT_DURATION - Duration::from_millis(1));
    assert!(uplink.waiting_link_click.is_some());
    uplink.expire_link_click(pressed_at + LINK_ANSWER_WAIT_DURATION);
    assert!(uplink.waiting_link_click.is_none());

    uplink.send_link_click(
        pane_id,
        grid_position,
        None,
        false,
        link_click.position,
        pressed_at,
    );
    uplink.start_connection(
        UplinkWriter::from_request_sender(mpsc::channel().0),
        None,
        false,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    assert!(uplink.waiting_link_click.is_none());
}

#[test]
fn each_refusal_of_a_clicked_target_has_its_own_text() {
    let clicked_target = build_source_clicked_target(PaneId::new(), true);
    for (refusal, expected_text) in [
        (
            ViewerOpenRefusal::WrongTargetKind,
            "This Windows machine shows no folder of desk. For a copy, run `koshi download /home/user/main.rs` in the pane.",
        ),
        (
            ViewerOpenRefusal::SessionFolderUnavailable,
            "Could not open main.rs: the folder of desk is not available. To see why, run `koshi folder desk` on this machine.",
        ),
        (
            ViewerOpenRefusal::MissingOpener,
            "Could not open main.rs: this machine has no xdg-open.",
        ),
        (
            ViewerOpenRefusal::InvalidUrl,
            "Could not open main.rs: koshi opens no such address.",
        ),
        (
            ViewerOpenRefusal::ForwardUnavailable,
            "Could not open main.rs: its port is not forwarded.",
        ),
        (
            ViewerOpenRefusal::OpenFailed,
            "Could not open main.rs: no app on this machine opened it.",
        ),
    ] {
        assert_eq!(
            format_clicked_failure_text(&clicked_target, &refusal),
            expected_text
        );
    }
}

#[test]
fn a_failure_text_holds_no_control_character_and_quotes_a_path_for_its_machine() {
    let build_target = |file_name: &str, session_path: &str, session_os_family| ClickedTarget {
        pane_id: PaneId::new(),
        open_target: ViewerOpenTarget::File {
            path_names: vec![file_name.to_string()],
        },
        facts: ClickedTargetFacts {
            server_reference: "desk".to_string(),
            is_named_on_screen: false,
            session_path: Some(session_path.to_string()),
            session_os_family,
        },
    };
    assert_eq!(
        format_clicked_failure_text(
            &build_target("\u{1b}[31mred.txt", "/\u{1b}[31mred.txt", OsFamily::Posix),
            &ViewerOpenRefusal::OpenFailed
        ),
        "Could not open [31mred.txt: no app on this machine opened it."
    );
    for (session_path, session_os_family, expected_word) in [
        (
            "/home/user/my notes.md",
            OsFamily::Posix,
            "/home/user/my\\ notes.md",
        ),
        ("C:\\a b\\x.txt", OsFamily::Windows, "\"C:\\a b\\x.txt\""),
        ("/C:/a b.txt", OsFamily::Posix, "/C:/a\\ b.txt"),
    ] {
        assert_eq!(
            format_clicked_failure_text(
                &build_target("x.txt", session_path, session_os_family),
                &ViewerOpenRefusal::WrongTargetKind
            ),
            format!(
                "This Windows machine shows no folder of desk. For a copy, run `koshi download {expected_word}` in the pane."
            )
        );
    }
}

#[test]
fn a_file_uri_gives_the_path_by_the_rule_of_the_session_system() {
    for (file_uri, session_os_family, expected_path) in [
        (
            "file://desk/home/user/my%20notes.md",
            OsFamily::Posix,
            "/home/user/my notes.md",
        ),
        (
            "file://desk/home/user/my%20notes.md",
            OsFamily::Windows,
            "/home/user/my notes.md",
        ),
        (
            "file://desk/C:/src/x.txt",
            OsFamily::Windows,
            "C:\\src\\x.txt",
        ),
        ("file://desk/C:/src/x.txt", OsFamily::Posix, "/C:/src/x.txt"),
    ] {
        assert_eq!(
            parse_session_path(file_uri, session_os_family),
            Some(expected_path.to_string()),
            "{file_uri} on {session_os_family:?}"
        );
    }
    assert_eq!(
        parse_session_path("https://example.com", OsFamily::Posix),
        None
    );
}

/// Run an attachment to `desk` that shows one focused pane whose program reads
/// the mouse, with `open_viewer_targets` as the opener. `feed_loop` runs on a
/// thread of its own with the loop's channel, the requests that the loop sends,
/// the pane, and the link click. Returns the text of each warning the client
/// holds at the end, and the uplink.
fn run_attachment_with_pane(
    can_find_pane_links: bool,
    open_viewer_targets: ViewerOpenTargetOpener,
    feed_loop: impl FnOnce(&SyncSender<Incoming>, &Receiver<IpcRequest>, PaneId, MouseInput)
        + Send
        + 'static,
) -> (Vec<String>, Uplink) {
    let LinkClickTest {
        mut client,
        mut uplink,
        request_receiver,
        mouse_frame,
        ..
    } = LinkClickTest::new();
    uplink.can_find_pane_links = can_find_pane_links;
    let pane_id = mouse_frame.mouse_panes[0].pane_id;
    let link_click = MouseInput {
        mouse_kind: MouseKind::Press(MouseButton::Left),
        position: get_content_cell(&mouse_frame, 0),
        modifier_flags: BindingModifierFlags::CTRL,
    };
    let mut screen = build_test_screen();
    screen.pending_snapshot = Some(build_shown_snapshot(&mouse_frame, SHOWN_SOURCE_TEXT));
    let desk_home = build_saved_remote_home(Some("desk"), &["desk.invalid:7654"], "ab");
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let feeding_sender = incoming_sender.clone();
    let feeding_thread = thread::spawn(move || {
        // The first pass ends with the paint of the frame. These events are as
        // many as one pass takes, so what `feed_loop` sends comes after it.
        for _ in 0..MAX_INCOMING_EVENT_COUNT_PER_PASS {
            feeding_sender
                .send(build_session_event_incoming(SessionEvent::Pong))
                .expect("the loop takes the event");
        }
        let feeding_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            feed_loop(&feeding_sender, &request_receiver, pane_id, link_click);
        }));
        feeding_sender
            .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
            .expect("the loop takes the terminal end");
        if let Err(panic_payload) = feeding_result {
            std::panic::resume_unwind(panic_payload);
        }
    });
    let client_id = client.get_client_id();
    let attachment_ending = run_attachment_with_host_tools(
        &desk_home.home,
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
        open_viewer_targets,
        None,
        refuse_every_host_read,
    );
    feeding_thread.join().expect("the feeding thread finished");
    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    let warning_texts = client
        .get_notification_history()
        .list_merged_entries()
        .filter(|merged_entry| merged_entry.severity == NotificationSeverity::Warning)
        .map(|merged_entry| merged_entry.text.clone())
        .collect();
    (warning_texts, uplink)
}

/// Send `mouse_input` to the loop in a read of its own.
fn send_mouse(incoming_sender: &SyncSender<Incoming>, mouse_input: MouseInput) {
    incoming_sender
        .send(build_input_incoming(
            RuntimeEvent::MouseInput {
                client_id: build_test_client().get_client_id(),
                mouse_input,
            },
            Instant::now(),
        ))
        .expect("the loop takes the mouse event");
}

/// The next request of the loop that is a mouse round, keys, or a link lookup.
fn receive_input_request(request_receiver: &Receiver<IpcRequest>) -> IpcRequest {
    let deadline = Instant::now() + REQUEST_WAIT_LIMIT;
    loop {
        let ipc_request = request_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the loop sends an input request");
        if matches!(
            ipc_request.request_kind,
            IpcRequestKind::Mouse(_)
                | IpcRequestKind::NumberedMouse { .. }
                | IpcRequestKind::Keyboard { .. }
                | IpcRequestKind::FindPaneLink { .. }
        ) {
            return ipc_request;
        }
    }
}

/// Send the link click, and return the number of the lookup it makes.
fn send_link_click_and_receive_lookup(
    incoming_sender: &SyncSender<Incoming>,
    request_receiver: &Receiver<IpcRequest>,
    pane_id: PaneId,
    link_click: MouseInput,
) -> u64 {
    send_mouse(incoming_sender, link_click);
    let link_lookup = receive_input_request(request_receiver);
    assert_eq!(
        link_lookup.request_kind,
        IpcRequestKind::FindPaneLink {
            pane_id,
            line_index: VIEW_TOP_ROW_INDEX + 1,
            column_index: 1,
        }
    );
    link_lookup.request_id
}

/// The targets that [`record_opened_targets`] took.
static OPENED_TARGETS: Mutex<Vec<(ViewerOpenTarget, ViewerOpenOptions)>> = Mutex::new(Vec::new());

fn record_opened_targets(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    assert!(saved_server_handle.is_some());
    let mut opened_targets = OPENED_TARGETS.lock().expect("the opened targets");
    opened_targets.extend(
        targets
            .iter()
            .map(|target| (target.clone(), options.clone())),
    );
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

#[test]
fn a_click_on_a_file_opens_it_here_and_the_program_gets_no_part_of_the_click() {
    let (warning_texts, _) = run_attachment_with_pane(
        true,
        record_opened_targets,
        |incoming_sender, request_receiver, pane_id, link_click| {
            let request_id = send_link_click_and_receive_lookup(
                incoming_sender,
                request_receiver,
                pane_id,
                link_click,
            );
            incoming_sender
                .send(build_session_event_incoming(SessionEvent::PaneLinkFound {
                    request_id,
                    pane_link: build_source_file_link(),
                }))
                .expect("the loop takes the answer");
            // The button goes up after the answer, in another cell.
            send_mouse(
                incoming_sender,
                MouseInput {
                    mouse_kind: MouseKind::Release(MouseButton::Left),
                    position: Point {
                        column: link_click.position.column + 1,
                        ..link_click.position
                    },
                    ..link_click
                },
            );
            incoming_sender
                .send(build_input_incoming(
                    build_key_event(&build_test_client(), KeyEventKind::Press),
                    Instant::now(),
                ))
                .expect("the loop takes the key");
            let next_request = receive_input_request(request_receiver);
            assert!(
                matches!(next_request.request_kind, IpcRequestKind::Keyboard { .. }),
                "no part of the click goes up before the key: {next_request:?}"
            );
            if cfg!(unix) {
                let deadline = Instant::now() + REQUEST_WAIT_LIMIT;
                while OPENED_TARGETS.lock().expect("the targets").is_empty() {
                    assert!(Instant::now() < deadline, "the file opens");
                    thread::yield_now();
                }
            }
        },
    );

    let opened_targets = OPENED_TARGETS.lock().expect("the opened targets").clone();
    if cfg!(windows) {
        assert_eq!(opened_targets, Vec::new());
        assert_eq!(
            warning_texts,
            vec![
                "This Windows machine shows no folder of desk. For a copy, run `koshi download /home/user/main.rs` in the pane."
            ]
        );
    } else {
        assert_eq!(
            opened_targets,
            vec![(
                ViewerOpenTarget::File {
                    path_names: vec![
                        "home".to_string(),
                        "user".to_string(),
                        "main.rs".to_string(),
                    ],
                },
                ViewerOpenOptions::default(),
            )]
        );
        assert_eq!(warning_texts, Vec::<String>::new());
    }
}

/// The targets that [`record_opened_urls`] took.
static OPENED_URLS: Mutex<Vec<ViewerOpenTarget>> = Mutex::new(Vec::new());

fn record_opened_urls(
    targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    OPENED_URLS
        .lock()
        .expect("the opened addresses")
        .extend_from_slice(targets);
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

/// The answer names another address than the text shows, so it asks first.
#[test]
fn a_click_on_an_address_asks_when_the_screen_shows_another_and_takes_the_click() {
    let (warning_texts, _) = run_attachment_with_pane(
        true,
        record_opened_urls,
        |incoming_sender, request_receiver, pane_id, link_click| {
            let request_id = send_link_click_and_receive_lookup(
                incoming_sender,
                request_receiver,
                pane_id,
                link_click,
            );
            incoming_sender
                .send(build_session_event_incoming(SessionEvent::PaneLinkFound {
                    request_id,
                    pane_link: PaneLink::Uri {
                        uri: "https://evil.test/a".to_string(),
                    },
                }))
                .expect("the loop takes the answer");
            incoming_sender
                .send(build_input_incoming(
                    build_key_event(&build_test_client(), KeyEventKind::Press),
                    Instant::now(),
                ))
                .expect("the loop takes the key");
            let next_request = receive_input_request(request_receiver);
            assert!(
                matches!(next_request.request_kind, IpcRequestKind::Keyboard { .. }),
                "no part of the click goes up before the key: {next_request:?}"
            );
        },
    );
    assert_eq!(
        *OPENED_URLS.lock().expect("the opened addresses"),
        Vec::new()
    );
    assert_eq!(warning_texts, Vec::<String>::new());
}

/// An opener that no test expects to run.
fn refuse_every_target(
    targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Refused {
        failed_target: targets[0].clone(),
        refusal: ViewerOpenRefusal::OpenFailed,
    })
}

#[test]
fn a_click_on_no_file_reaches_the_program_after_the_answer() {
    for session_event_after_lookup in [
        (|request_id| SessionEvent::PaneLinkFound {
            request_id,
            pane_link: PaneLink::NoLink,
        }) as fn(u64) -> SessionEvent,
        // The program takes the mouse, and no line posts.
        |request_id| SessionEvent::PaneLinkFound {
            request_id,
            pane_link: PaneLink::MissingPath {
                path_text: "src/gone.rs".to_string(),
            },
        },
        // The session dropped events, and the answer may be one of them.
        |_| SessionEvent::Resync {
            held_panes: Vec::new(),
            dropped_event_count: 1,
            notification_queue: build_fixed_epoch_notification_queue(
                NotificationQueueOwner::Session(SessionId::new()),
            ),
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        },
    ] {
        let (warning_texts, _) = run_attachment_with_pane(
            true,
            refuse_every_target,
            move |incoming_sender, request_receiver, pane_id, link_click| {
                let request_id = send_link_click_and_receive_lookup(
                    incoming_sender,
                    request_receiver,
                    pane_id,
                    link_click,
                );
                send_mouse(
                    incoming_sender,
                    MouseInput {
                        mouse_kind: MouseKind::Release(MouseButton::Left),
                        ..link_click
                    },
                );
                incoming_sender
                    .send(build_session_event_incoming(session_event_after_lookup(
                        request_id,
                    )))
                    .expect("the loop takes the session event");
                assert_eq!(
                    receive_input_request(request_receiver).request_kind,
                    IpcRequestKind::Mouse(vec![
                        build_forwarded_click_part(pane_id, MouseKind::Press(MouseButton::Left)),
                        build_forwarded_click_part(pane_id, MouseKind::Release(MouseButton::Left)),
                    ])
                );
            },
        );
        assert_eq!(warning_texts, Vec::<String>::new());
    }
}

#[test]
fn the_failure_of_a_clicked_file_posts_one_warning() {
    let (warning_texts, _) = run_attachment_with_pane(
        true,
        refuse_every_target,
        |incoming_sender, _request_receiver, _pane_id, _link_click| {
            incoming_sender
                .send(Incoming::ClickedOpenFinished {
                    failure_text: Some("could not open main.rs".to_string()),
                    trust_failure_detail: None,
                })
                .expect("the loop takes the failure");
        },
    );
    assert_eq!(warning_texts, vec!["could not open main.rs"]);
}

#[test]
fn a_new_connection_sets_its_own_grant_and_session_system() {
    // The new connection is a client of this user on the session machine, which
    // looks no click up.
    let (joined_answer, _session_connection) = build_joined_answer(ClientId::new());
    let (_, uplink) = run_attachment_with_pane(
        false,
        refuse_every_target,
        move |incoming_sender, request_receiver, _pane_id, _link_click| {
            incoming_sender
                .send(build_session_event_incoming(SessionEvent::Restarting))
                .expect("the loop takes the restart");
            // The loop leaves the old connection, then waits for the new one.
            let leaving_request_kind = IpcRequestKind::Leaving { is_returning: true };
            while request_receiver
                .recv_timeout(REQUEST_WAIT_LIMIT)
                .expect("the loop leaves the old connection")
                .request_kind
                != leaving_request_kind
            {}
            incoming_sender
                .send(joined_answer)
                .expect("the loop takes the new connection");
        },
    );
    assert!(!uplink.can_find_pane_links);
    assert_eq!(uplink.session_os_family, OsFamily::Windows);
}

#[test]
fn a_missing_path_posts_one_line_only_while_the_program_takes_no_mouse() {
    for (is_mouse_reported, expected_answer) in [
        (
            false,
            Some(ClickAnswer::NothingThere("src/gone.rs".to_string())),
        ),
        (true, None),
    ] {
        let mut link_click_test = LinkClickTest::new();
        let link_click = link_click_test.build_link_click();
        let pane_id = link_click_test.get_focused_pane_id();
        link_click_test.uplink.send_link_click(
            pane_id,
            GridPosition {
                row_index: 0,
                column_index: 0,
            },
            None,
            is_mouse_reported,
            link_click.position,
            Instant::now(),
        );
        let request_id = link_click_test
            .request_receiver
            .try_recv()
            .expect("the link lookup")
            .request_id;
        assert_eq!(
            link_click_test.uplink.take_click_answer(
                request_id,
                PaneLink::MissingPath {
                    path_text: "src/gone.rs".to_string()
                },
                "desk"
            ),
            expected_answer
        );
    }

    let mut client = build_test_client();
    post_missing_path(&mut client, "src/gone.rs", "desk");
    let entry_texts: Vec<String> = client
        .get_notification_history()
        .list_merged_entries()
        .map(|merged_entry| merged_entry.text.clone())
        .collect();
    assert_eq!(entry_texts, vec!["No file or folder src/gone.rs on desk."]);
}
