//! Tests for [`LocalEcho`]: a terminal engine plays the pane on the other
//! machine, each frame names the inputs the pane took and settled, and every
//! test reads the cursor's row as the viewer draws it, with `|` at the cursor.

use std::sync::mpsc;
use std::thread;

use koshi_core::command::{CommandEnvelope, CommandSource, NewTabArgs, WriteToPaneArgs};
use koshi_core::ids::{ClientId, CommandId, SessionId};
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeyEventKind, NamedKey};
use koshi_core::mouse::{MouseButton, MouseKind};
use koshi_core::process::PtySize;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::frame::FramePane;
use koshi_ipc::protocol::{ConnectionToken, IpcRequest};
use koshi_renderer::snapshot::PaneSnapshot;
use koshi_runtime::runtime::event::RuntimeEvent;
use koshi_runtime::runtime::painted_update::ReceivedPaneView;
use koshi_terminal::engine::TerminalEngine;

use super::*;
use crate::attach::paint::build_render_snapshot;
use crate::attach::tests::{
    build_input_incoming, build_key_inputs_for_text, build_local_echo_config_change,
    build_plain_chord, build_remote_home, build_test_painted_frame, build_test_screen,
    build_test_uplink, OLD_CONNECTION_TOKEN, TEXT_ONLY_ATTACH_SETTINGS,
};
use crate::attach::{
    build_incoming_channel, run_attachment, AttachmentEnding, Incoming, INITIAL_CONNECTION_INDEX,
};
use crate::terminal::CellSizeQuery;
use crate::tests::{build_key_input_for_chord, build_test_client};

/// What a shell writes for its prompt: `$ `, then OSC 133 `B`.
const PROMPT: &str = "$ \x1b]133;B\x07";

/// A viewer of one pane on another machine.
struct EchoScene {
    local_echo: LocalEcho,
    /// The pane as the session holds it.
    terminal_engine: TerminalEngine,
    pane_id: PaneId,
    /// The pane each frame names as the one that takes the keys.
    typed_pane_id: Option<PaneId>,
    dropped_input_request_count: u64,
    view_row_offset: usize,
    taken_input_sequence: u64,
    settled_input_sequence: u64,
    /// The time of the scene's clock.
    current_time: Instant,
    next_request_id: u64,
    render_snapshot: RenderSnapshot,
}

impl EchoScene {
    /// A viewer with `local-echo "always"` that attached to a blank pane of
    /// `column_count` columns and 4 rows, and read its first frame.
    fn from_blank_pane(column_count: u16) -> Self {
        let pane_id = PaneId::new();
        let mut echo_scene = EchoScene {
            local_echo: LocalEcho::new(true, LocalEchoMode::Always),
            terminal_engine: TerminalEngine::from_pty_size(PtySize {
                column_count,
                row_count: 4,
            }),
            pane_id,
            typed_pane_id: Some(pane_id),
            dropped_input_request_count: 0,
            view_row_offset: 0,
            taken_input_sequence: 0,
            settled_input_sequence: 0,
            current_time: Instant::now(),
            next_request_id: 1,
            render_snapshot: build_render_snapshot(&ReceivedPaintedFrame {
                update_sequence: 1,
                painted_frame: Arc::new(build_test_painted_frame()),
                placement_preview: None,
                pane_views: Vec::new(),
            }),
        };
        echo_scene.show_output("");
        echo_scene
    }

    /// A viewer at the third prompt of a shell that sends OSC 133 `B`, after
    /// two empty lines, with every input settled.
    fn from_marked_shell() -> Self {
        let mut echo_scene = Self::from_blank_pane(20);
        echo_scene.show_output(PROMPT);
        for _ in 0..2 {
            echo_scene.press(NamedKey::Enter);
            echo_scene.show_settled(&format!("\r\n{PROMPT}"));
        }
        echo_scene
    }

    /// A viewer at the prompt of a shell that sends no marks, after an empty
    /// line, with every input settled.
    fn from_unmarked_shell() -> Self {
        let mut echo_scene = Self::from_blank_pane(20);
        echo_scene.press(NamedKey::Enter);
        echo_scene.show_settled("\r\n$ ");
        echo_scene
    }

    /// A viewer with `local-echo "auto"` that read a prompt and measured no
    /// round trip, and sent nothing.
    fn from_waiting_auto_viewer() -> Self {
        let mut echo_scene = Self::from_blank_pane(20);
        echo_scene.local_echo = LocalEcho::new(true, LocalEchoMode::Auto);
        echo_scene.show_output(PROMPT);
        echo_scene
    }

    /// Send `request_kind` and give back what goes up.
    fn send(&mut self, mut request_kind: IpcRequestKind) -> IpcRequestKind {
        self.local_echo
            .record_request(&mut request_kind, self.next_request_id, self.current_time);
        self.next_request_id += 1;
        request_kind
    }

    /// Send `key_inputs` in one request and give back their numbers.
    fn send_key_inputs(&mut self, key_inputs: Vec<KeyInput>) -> Vec<Option<u64>> {
        let IpcRequestKind::Keyboard { key_inputs, .. } = self.send(IpcRequestKind::Keyboard {
            key_inputs,
            painted_input_pane_moved_by_others_count: 0,
        }) else {
            panic!("a keyboard request stays a keyboard request");
        };
        key_inputs
            .iter()
            .map(|key_input| key_input.input_sequence.map(NonZeroU64::get))
            .collect()
    }

    fn type_text(&mut self, typed_text: &str) {
        let key_inputs = typed_text
            .chars()
            .map(|character| build_key_input_for_chord(build_plain_chord(character)))
            .collect();
        self.send_key_inputs(key_inputs);
    }

    fn press(&mut self, named_key: NamedKey) {
        self.press_chord(BindingModifierFlags::NONE, Key::Named(named_key));
    }

    fn press_control(&mut self, character: char) {
        self.press_chord(BindingModifierFlags::CTRL, Key::Char(character));
    }

    fn press_chord(&mut self, modifier_flags: BindingModifierFlags, key: Key) {
        self.send_key_inputs(vec![build_key_input_for_chord(KeyChord::from_parts(
            modifier_flags,
            key,
        ))]);
    }

    /// The pane writes `pane_output` after it took every sent input, and all
    /// of them are settled.
    fn show_settled(&mut self, pane_output: &str) {
        self.settled_input_sequence = self.local_echo.last_input_sequence;
        self.show_taken(pane_output);
    }

    /// The pane writes `pane_output` after it took every sent input.
    fn show_taken(&mut self, pane_output: &str) {
        self.taken_input_sequence = self.local_echo.last_input_sequence;
        self.show_output(pane_output);
    }

    /// The pane writes `pane_output` after it took `untaken_input_count`
    /// inputs fewer than were sent, and those it took are settled.
    fn show_settled_before(&mut self, untaken_input_count: u64, pane_output: &str) {
        self.settled_input_sequence = self.local_echo.last_input_sequence - untaken_input_count;
        self.taken_input_sequence = self.settled_input_sequence;
        self.show_output(pane_output);
    }

    /// The keys go to a new blank pane from the next frame on.
    fn move_keys_to_new_pane(&mut self) {
        self.pane_id = PaneId::new();
        self.typed_pane_id = Some(self.pane_id);
        self.terminal_engine = TerminalEngine::from_pty_size(PtySize {
            column_count: 20,
            row_count: 4,
        });
        self.taken_input_sequence = 0;
        self.settled_input_sequence = 0;
    }

    /// The pane writes `pane_output`, takes no new input, and the viewer reads
    /// the frame.
    fn show_output(&mut self, pane_output: &str) {
        let received_painted_frame = self.build_received_frame(pane_output);
        self.local_echo.take_frame_numbers(&received_painted_frame);
        self.render_snapshot = build_render_snapshot(&received_painted_frame);
        self.local_echo.take_render_snapshot(&self.render_snapshot);
    }

    /// The frame the session sends after the pane wrote `pane_output`.
    fn build_received_frame(&mut self, pane_output: &str) -> ReceivedPaintedFrame {
        let _device_query_replies = self
            .terminal_engine
            .process_pty_output(pane_output.as_bytes());
        let terminal_state = self.terminal_engine.get_terminal_state();
        let (row_index, column_index) = terminal_state.get_active_cursor_position();
        let empty_pane_snapshot = PaneSnapshot::from_empty_pane(self.pane_id);
        let mut painted_frame = build_test_painted_frame();
        painted_frame.client_snapshot.typed_pane_id = self.typed_pane_id;
        painted_frame.client_snapshot.dropped_input_request_count =
            self.dropped_input_request_count;
        painted_frame.pane_snapshots = vec![FramePane {
            pane_id: self.pane_id,
            pane_name: None,
            pane_folder: None,
            image_placement_snapshots: Vec::new(),
            hyperlinks: Vec::new(),
            is_reverse_video: false,
            mouse_tracking: empty_pane_snapshot.mouse_tracking,
            is_alternate_scroll_enabled: false,
            is_on_alt_screen: false,
            selection_spans: None,
            has_selection: false,
            is_waiting: false,
            taken_input_sequence: NonZeroU64::new(self.taken_input_sequence)
                .filter(|_| self.taken_input_sequence > self.settled_input_sequence),
            settled_input_sequence: NonZeroU64::new(self.settled_input_sequence),
            prompt_input_sequence: NonZeroU64::new(self.taken_input_sequence)
                .filter(|_| pane_output.contains("\x1b]133;B")),
        }];
        ReceivedPaintedFrame {
            update_sequence: 1,
            painted_frame: Arc::new(painted_frame),
            placement_preview: None,
            pane_views: vec![ReceivedPaneView {
                pane_id: self.pane_id,
                cursor_snapshot: CursorSnapshot {
                    row_index,
                    column_index,
                    is_visible: terminal_state.is_cursor_visible(),
                    ..empty_pane_snapshot.cursor_snapshot
                },
                view_top_row_index: 0,
                retained_line_count: 0,
                terminal_grid_view: Some(GridView::from_grid(
                    terminal_state.get_active_grid(),
                    self.view_row_offset,
                )),
            }],
        }
    }

    /// The snapshot the viewer paints: the last frame with the predicted echo
    /// over it.
    fn build_painted_snapshot(&self) -> RenderSnapshot {
        self.local_echo
            .build_predicted_echo(self.current_time)
            .and_then(|predicted_echo| predicted_echo.build_echoed_snapshot(&self.render_snapshot))
            .unwrap_or_else(|| self.render_snapshot.clone())
    }

    /// The cursor's row as the viewer draws it, without trailing blanks and
    /// with `|` at the cursor.
    fn read_painted_line(&self) -> String {
        read_cursor_line(&self.build_painted_snapshot())
    }

    /// Whether the viewer draws the session's frame and nothing over it.
    fn is_frame_alone_painted(&self) -> bool {
        self.local_echo
            .build_predicted_echo(self.current_time)
            .is_none()
    }

    /// The underlined characters of the cursor's row, as the viewer draws it.
    fn read_underlined_text(&self) -> String {
        let painted_snapshot = self.build_painted_snapshot();
        list_cursor_row_cells(&painted_snapshot)
            .iter()
            .filter(|cell| {
                cell.get_style().get_attributes().get_underline_style() != UnderlineStyle::None
            })
            .map(Cell::get_character)
            .collect()
    }

    /// Answer a round trip request `round_trip_ms` milliseconds after it went
    /// up.
    fn measure_round_trip(&mut self, round_trip_ms: u64) {
        let request_id = self.next_request_id;
        self.send(IpcRequestKind::MeasureRoundTrip);
        self.local_echo.take_round_trip_answer(
            request_id,
            self.current_time + Duration::from_millis(round_trip_ms),
            Some(&self.render_snapshot),
        );
    }

    fn advance_clock(&mut self, elapsed_ms: u64) {
        self.current_time += Duration::from_millis(elapsed_ms);
    }
}

fn list_cursor_row_cells(render_snapshot: &RenderSnapshot) -> Vec<Cell> {
    let pane_snapshot = &render_snapshot.pane_snapshots[0];
    let terminal_grid_view = pane_snapshot
        .terminal_grid_view
        .as_ref()
        .expect("the frame shows the pane");
    terminal_grid_view.row_snapshots[usize::from(pane_snapshot.cursor_snapshot.row_index)]
        .decode_row_cells()
}

fn read_cursor_line(render_snapshot: &RenderSnapshot) -> String {
    let mut line_text: String = list_cursor_row_cells(render_snapshot)
        .iter()
        .map(Cell::get_character)
        .collect();
    let cursor_column = render_snapshot.pane_snapshots[0]
        .cursor_snapshot
        .column_index;
    line_text.insert(usize::from(cursor_column), '|');
    line_text.trim_end().to_string()
}

#[test]
fn the_first_glyph_after_a_marked_prompt_shows_before_its_frame() {
    let mut echo_scene = EchoScene::from_marked_shell();

    echo_scene.type_text("l");

    assert_eq!(echo_scene.read_painted_line(), "$ l|");
    assert_eq!(read_cursor_line(&echo_scene.render_snapshot), "$ |");
}

#[test]
fn without_marks_the_first_glyph_waits_for_its_frame_and_the_next_does_not() {
    let mut echo_scene = EchoScene::from_unmarked_shell();

    echo_scene.type_text("l");
    assert_eq!(echo_scene.read_painted_line(), "$ |");

    echo_scene.show_taken("l");
    echo_scene.type_text("s");
    assert_eq!(echo_scene.read_painted_line(), "$ ls|");
}

#[test]
fn the_first_glyph_after_an_attach_confirms_the_epoch_with_its_frame() {
    let mut echo_scene = EchoScene::from_blank_pane(20);
    echo_scene.show_output(PROMPT);

    echo_scene.type_text("l");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_taken("l");
    echo_scene.type_text("s");

    assert_eq!(echo_scene.read_painted_line(), "$ ls|");
}

#[test]
fn the_first_glyph_after_the_round_trip_answer_confirms_the_epoch_with_its_frame() {
    let mut echo_scene = EchoScene::from_waiting_auto_viewer();

    echo_scene.measure_round_trip(50);
    echo_scene.type_text("l");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_taken("l");
    echo_scene.type_text("s");

    assert_eq!(echo_scene.read_painted_line(), "$ ls|");
}

#[test]
fn the_first_glyph_after_the_setting_turns_on_confirms_the_epoch_with_its_frame() {
    let mut echo_scene = EchoScene::from_waiting_auto_viewer();

    echo_scene
        .local_echo
        .set_local_echo_mode(LocalEchoMode::Always, Some(&echo_scene.render_snapshot));
    echo_scene.type_text("l");
    echo_scene.show_taken("l");
    echo_scene.type_text("s");

    assert_eq!(echo_scene.read_painted_line(), "$ ls|");
}

#[test]
fn an_input_before_the_round_trip_answer_holds_the_next_key_only_when_it_wrote_bytes() {
    let read_line_after_two_keys = |build_request: fn(PaneId) -> IpcRequestKind| {
        let mut echo_scene = EchoScene::from_waiting_auto_viewer();
        echo_scene.send(build_request(echo_scene.pane_id));
        echo_scene.measure_round_trip(50);
        echo_scene.type_text("l");
        echo_scene.show_taken("l");
        echo_scene.type_text("s");
        echo_scene.read_painted_line()
    };
    let no_byte_request_builders: [fn(PaneId) -> IpcRequestKind; 3] = [
        |_| build_mouse_request(),
        |_| build_command_request(),
        |_| build_mouse_report_request(PaneId::new()),
    ];
    let byte_request_builders: [fn(PaneId) -> IpcRequestKind; 2] =
        [build_mouse_report_request, build_write_command_request];

    for build_request in no_byte_request_builders {
        assert_eq!(read_line_after_two_keys(build_request), "$ ls|");
    }
    for build_request in byte_request_builders {
        assert_eq!(read_line_after_two_keys(build_request), "$ l|");
    }
}

#[test]
fn a_frame_of_the_connection_before_gives_the_first_key_no_place() {
    let mut echo_scene = EchoScene::from_waiting_auto_viewer();
    echo_scene.local_echo.reset_connection();

    echo_scene.measure_round_trip(50);
    echo_scene.type_text("l");
    echo_scene.show_taken("l");
    echo_scene.type_text("s");

    assert!(echo_scene.is_frame_alone_painted());
}

/// Run one attachment to another machine that starts with `local_echo_mode`:
/// it reads a frame with a prompt, then the event `build_start_event` gives for
/// the `request_id` of its first heartbeat, then types `l`, reads the frame that
/// shows it, and types `s`. Returns what the last paint draws over the frame: the
/// column and the character of each cell.
fn run_attachment_that_types_two_keys(
    local_echo_mode: LocalEchoMode,
    build_start_event: impl FnOnce(u64) -> Incoming + Send + 'static,
) -> Vec<(u16, char)> {
    let mut echo_scene = EchoScene::from_blank_pane(20);
    let pane_id = echo_scene.pane_id;
    let prompt_frame = echo_scene.build_received_frame("$ ");
    echo_scene.taken_input_sequence = 1;
    let echo_frame = ReceivedPaintedFrame {
        update_sequence: 2,
        ..echo_scene.build_received_frame("l")
    };
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let loop_incoming_sender = incoming_sender.clone();
    let (request_sender, request_receiver) = mpsc::channel();
    let session_thread = thread::spawn(move || {
        let send_incoming = |incoming_event| {
            incoming_sender
                .send(incoming_event)
                .expect("the loop's channel takes it");
        };
        let send_frame = |received_painted_frame| {
            send_incoming(Incoming::Painted {
                connection_index: INITIAL_CONNECTION_INDEX,
                received_painted_frame: Box::new(received_painted_frame),
            });
        };
        let send_key = |key_text| {
            send_incoming(build_input_incoming(
                RuntimeEvent::KeyInput {
                    client_id: ClientId::new(),
                    key_input: build_key_inputs_for_text(key_text)[0].clone(),
                },
                Instant::now(),
            ));
        };
        let wait_for_request = |is_expected: fn(&IpcRequestKind) -> bool| loop {
            let sent_request: IpcRequest = request_receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the loop queues the request inside 10 seconds");
            if is_expected(&sent_request.request_kind) {
                return sent_request.request_id;
            }
        };
        let is_heartbeat = |request_kind: &IpcRequestKind| {
            matches!(
                request_kind,
                IpcRequestKind::Ping | IpcRequestKind::MeasureRoundTrip
            )
        };
        let is_keyboard =
            |request_kind: &IpcRequestKind| matches!(request_kind, IpcRequestKind::Keyboard { .. });
        send_frame(prompt_frame);
        let heartbeat_request_id = wait_for_request(is_heartbeat);
        thread::sleep(PREDICTION_START_ROUND_TRIP_DURATION + Duration::from_millis(10));
        send_incoming(build_start_event(heartbeat_request_id));
        send_key("l");
        wait_for_request(is_keyboard);
        send_frame(echo_frame);
        send_key("s");
        wait_for_request(is_keyboard);
        send_incoming(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
    });
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let mut screen = build_test_screen();
    let mut uplink = build_test_uplink(request_sender);
    uplink.remote_link_timeout_ms = 60_000;
    uplink.local_echo = LocalEcho::new(true, local_echo_mode);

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
        &mut CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        loop_incoming_sender,
        incoming_receiver,
        None,
    );

    session_thread.join().expect("the session thread ends");
    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    let shown_predicted_echo = screen
        .shown_predicted_echo
        .expect("the last paint draws typed text");
    assert_eq!(shown_predicted_echo.pane_id, pane_id);
    shown_predicted_echo
        .echo_cell_by_column
        .iter()
        .map(|(&column_index, echo_cell)| (column_index, echo_cell.character))
        .collect()
}

#[test]
fn the_second_key_after_a_join_is_drawn_when_the_round_trip_answer_follows_the_first_frame() {
    let drawn_characters =
        run_attachment_that_types_two_keys(LocalEchoMode::Auto, |request_id| Incoming::Frame {
            connection_index: INITIAL_CONNECTION_INDEX,
            session_event_result: Ok(SessionEvent::RoundTripAnswer {
                request_id,
                session_uptime: None,
            }),
        });

    assert_eq!(drawn_characters, vec![(2, 'l'), (3, 's')]);
}

#[test]
fn the_second_key_after_the_setting_turns_on_is_drawn() {
    let drawn_characters = run_attachment_that_types_two_keys(LocalEchoMode::Never, |_| {
        build_local_echo_config_change(LocalEchoMode::Always)
    });

    assert_eq!(drawn_characters, vec![(2, 'l'), (3, 's')]);
}

#[test]
fn a_prompt_after_an_attach_confirms_no_line_that_was_sent_before_it() {
    let mut echo_scene = EchoScene::from_blank_pane(20);
    echo_scene.type_text("sudo x");
    echo_scene.press(NamedKey::Enter);

    echo_scene.show_settled(&format!("sudo x\r\n{PROMPT}"));
    echo_scene.type_text("p");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_key_after_one_with_no_number_confirms_nothing_before_it_settles() {
    let mut echo_scene = EchoScene::from_blank_pane(20);
    echo_scene.local_echo = LocalEcho::new(true, LocalEchoMode::Auto);
    echo_scene.show_output("$ ");
    echo_scene.type_text("a");
    echo_scene.measure_round_trip(31);
    echo_scene.show_output("a");

    echo_scene.type_text("b");
    echo_scene.show_taken("b");
    echo_scene.type_text("c");
    assert!(echo_scene.is_frame_alone_painted());

    echo_scene.show_settled("c");
    echo_scene.type_text("d");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_taken("d");
    echo_scene.type_text("e");
    assert_eq!(echo_scene.read_painted_line(), "$ abcde|");
}

#[test]
fn a_password_after_sudo_is_never_drawn() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("sudo true");
    assert_eq!(echo_scene.read_painted_line(), "$ sudo true|");
    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("sudo true\r\nPassword:");

    for password_character in ["h", "u", "n"] {
        echo_scene.type_text(password_character);
        assert!(echo_scene.is_frame_alone_painted());
    }
    echo_scene.show_settled("");
    echo_scene.type_text("ter2");
    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "Password:|");

    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled(&format!("\r\n{PROMPT}"));
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_password_typed_before_any_frame_answers_is_never_drawn() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("sudo true");
    echo_scene.press(NamedKey::Enter);
    echo_scene.type_text("hunter2");
    assert_eq!(echo_scene.read_painted_line(), "$ sudo true|");

    echo_scene.show_settled_before(7, "sudo true\r\nPassword:");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_settled_before(3, "");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_settled("");
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn text_hidden_by_read_after_an_echoed_line_is_never_drawn() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("./ask");
    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("./ask\r\nName: ");
    echo_scene.type_text("a");
    assert_eq!(echo_scene.read_painted_line(), "Name: |");
    echo_scene.show_taken("a");
    echo_scene.type_text("l");
    assert_eq!(echo_scene.read_painted_line(), "Name: al|");

    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("l\r\nSecret: ");
    echo_scene.type_text("xyz");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_settled("");
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_prompt_after_a_command_typed_ahead_does_not_confirm_its_password() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("sleep 5");
    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("sleep 5\r\n");
    echo_scene.type_text("sudo x");
    echo_scene.press(NamedKey::Enter);

    echo_scene.show_settled(&format!("sudo x\r\n{PROMPT}"));
    echo_scene.type_text("p");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_refuted_prediction_leaves_the_frame_as_the_session_sent_it() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("x");
    assert_eq!(echo_scene.read_painted_line(), "$ x|");

    echo_scene.show_settled("*");

    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "$ *|");
}

#[test]
fn keys_after_a_refuted_one_are_predicted_again_from_the_frame() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");

    echo_scene.show_settled_before(1, "*");
    assert_eq!(echo_scene.read_painted_line(), "$ *|");

    echo_scene.type_text("c");
    echo_scene.show_taken("bc");
    echo_scene.type_text("d");
    assert_eq!(echo_scene.read_painted_line(), "$ *bcd|");
}

#[test]
fn a_cursor_at_no_predicted_place_refutes_the_epoch() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.press(NamedKey::Backspace);
    echo_scene.show_settled("\x1b[2J\x1b[H");

    echo_scene.type_text("a");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_key_typed_before_a_slow_prompt_is_drawn_after_the_prompt() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("\r\n");
    echo_scene.type_text("l");
    assert_eq!(echo_scene.read_painted_line(), "|");

    echo_scene.show_output(PROMPT);

    assert_eq!(echo_scene.read_painted_line(), "$ l|");
}

#[test]
fn a_drawn_key_moves_with_a_prompt_that_other_output_pushed_down() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");

    echo_scene.show_output(&format!("\r\n[1] done\r\n{PROMPT}"));

    assert_eq!(echo_scene.read_painted_line(), "$ a|");
}

#[test]
fn output_that_leaves_the_input_line_keeps_the_drawing() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.show_settled("a");

    echo_scene.show_output("\x1b7\x1b[H12:01\x1b8");
    echo_scene.type_text("b");

    assert_eq!(echo_scene.read_painted_line(), "$ ab|");
}

#[test]
fn a_space_and_a_backspace_confirm_no_epoch() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.type_text(" ");
    echo_scene.show_taken(" ");
    echo_scene.type_text("a");
    assert!(echo_scene.is_frame_alone_painted());

    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.press(NamedKey::Backspace);
    echo_scene.show_taken("\x08 \x08");
    echo_scene.type_text("a");
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_character_its_cell_showed_already_confirms_no_epoch() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.show_output("ab\x1b[2D");

    echo_scene.type_text("a");
    echo_scene.show_taken("a");
    echo_scene.type_text("b");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn escape_in_an_editor_stops_the_drawing_until_a_glyph_confirms_it() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("vim");
    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("vim\r\n\x1b[?1049h\x1b[H");
    echo_scene.type_text("i");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_settled("");
    echo_scene.type_text("a");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_taken("a");
    echo_scene.type_text("b");
    assert_eq!(echo_scene.read_painted_line(), "ab|");

    echo_scene.press(NamedKey::Esc);
    echo_scene.show_settled("b\x08");
    echo_scene.type_text("j");

    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "a|b");
}

#[test]
fn a_program_that_shows_each_key_after_it_settled_gets_no_drawing() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    for (typed_character, painted_line) in [("a", "$ a|"), ("b", "$ ab|"), ("c", "$ abc|")] {
        echo_scene.type_text(typed_character);
        assert!(echo_scene.is_frame_alone_painted());
        echo_scene.show_settled("");
        assert!(echo_scene.is_frame_alone_painted());
        echo_scene.show_output(typed_character);
        assert_eq!(echo_scene.read_painted_line(), painted_line);
    }
}

#[test]
fn a_key_that_another_typist_pushed_aside_is_refuted() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    assert_eq!(echo_scene.read_painted_line(), "$ a|");

    echo_scene.show_settled("ba");

    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "$ ba|");
}

#[test]
fn text_a_program_hides_with_no_input_before_it_is_drawn_until_a_settled_frame() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.type_text("y");
    echo_scene.show_taken("y");
    echo_scene.type_text("pw");
    assert_eq!(echo_scene.read_painted_line(), "$ ypw|");

    echo_scene.show_settled("\r\nPassword:");

    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.type_text("d");
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn text_typed_at_a_question_printed_after_the_last_key_settled_is_never_drawn() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.type_text("y");
    echo_scene.show_taken("y");
    echo_scene.show_settled("");
    echo_scene.show_output("\r\nPassword:");

    for password_character in ["h", "u", "n"] {
        echo_scene.type_text(password_character);
        assert!(echo_scene.is_frame_alone_painted());
    }
    echo_scene.show_settled("");
    echo_scene.type_text("ter2");
    assert!(echo_scene.is_frame_alone_painted());

    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("\r\n$ ");
    echo_scene.type_text("l");
    echo_scene.show_taken("l");
    echo_scene.type_text("s");
    assert_eq!(echo_scene.read_painted_line(), "$ ls|");
}

#[test]
fn a_question_that_leaves_the_cursor_in_the_same_cell_hides_the_text_after_it() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.show_output("\r\n\r\nPass? ");
    echo_scene.type_text("y");
    echo_scene.show_taken("y");
    echo_scene.show_settled("");
    let cursor_snapshot = echo_scene.render_snapshot.pane_snapshots[0].cursor_snapshot;

    echo_scene.show_output("\r\nSecret:");
    echo_scene.type_text("p");

    assert_eq!(
        echo_scene.render_snapshot.pane_snapshots[0].cursor_snapshot,
        cursor_snapshot
    );
    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "Secret:|");
}

#[test]
fn a_question_clears_the_text_typed_before_it_arrived() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.type_text("y");
    echo_scene.show_taken("y");
    echo_scene.show_settled("");
    echo_scene.type_text("pw");
    assert_eq!(echo_scene.read_painted_line(), "$ ypw|");

    echo_scene.show_output("\r\nPassword:");

    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "Password:|");
}

#[test]
fn a_glyph_with_the_cursor_at_a_question_confirms_no_epoch() {
    let mut echo_scene = EchoScene::from_unmarked_shell();
    echo_scene.type_text("ypw");

    echo_scene.taken_input_sequence = echo_scene.local_echo.last_input_sequence - 2;
    echo_scene.show_output("y\r\nPassword:");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_cursor_hidden_in_the_frame_that_settles_a_key_is_checked_when_it_shows_again() {
    for (pane_output, painted_line) in [
        ("\x1b[?25h", "$ yz|"),
        ("\r\nPassword:\x1b[?25h", "Password:|"),
    ] {
        let mut echo_scene = EchoScene::from_unmarked_shell();
        echo_scene.type_text("y");
        echo_scene.show_taken("y");
        echo_scene.show_settled("\x1b[?25l");

        echo_scene.show_output(pane_output);
        echo_scene.type_text("z");

        assert_eq!(echo_scene.read_painted_line(), painted_line);
    }
}

#[test]
fn a_resized_or_scrolled_pane_is_drawn_as_the_frame_shows_it() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.terminal_engine.resize_terminal_state(PtySize {
        column_count: 30,
        row_count: 4,
    });
    echo_scene.show_output("");
    assert!(echo_scene.is_frame_alone_painted());

    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.view_row_offset = 1;
    echo_scene.show_output("");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_settled(&format!("\r\n{PROMPT}"));
    echo_scene.type_text("b");
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn keys_that_go_to_another_pane_drop_every_prediction() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.typed_pane_id = Some(PaneId::new());

    echo_scene.show_output("");
    assert!(echo_scene.is_frame_alone_painted());

    echo_scene.type_text("b");
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn the_first_glyph_in_another_pane_confirms_the_epoch_with_its_frame() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.show_taken("a");
    echo_scene.send(build_command_request());
    echo_scene.move_keys_to_new_pane();
    echo_scene.show_output("> ");
    assert!(echo_scene.is_frame_alone_painted());

    echo_scene.type_text("b");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.show_taken("b");
    echo_scene.type_text("c");

    assert_eq!(echo_scene.read_painted_line(), "> bc|");
}

#[test]
fn keys_sent_before_the_frame_of_another_pane_get_their_place_in_that_pane() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.send(build_command_request());
    echo_scene.type_text("bc");
    assert!(echo_scene.is_frame_alone_painted());
    echo_scene.move_keys_to_new_pane();
    echo_scene.show_output("> ");
    assert!(echo_scene.is_frame_alone_painted());

    echo_scene.show_settled_before(1, "b");

    assert_eq!(echo_scene.read_painted_line(), "> bc|");
}

#[test]
fn a_click_that_another_pane_took_waits_until_that_pane_settled_it() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.move_keys_to_new_pane();
    let click = build_mouse_report_request(echo_scene.pane_id);
    echo_scene.send(click);
    echo_scene.show_taken("> ");

    echo_scene.type_text("b");
    echo_scene.taken_input_sequence = echo_scene.local_echo.last_input_sequence;
    echo_scene.show_output("b");
    echo_scene.type_text("c");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_dropped_input_request_drops_every_prediction() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.dropped_input_request_count = 1;

    echo_scene.show_output("");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_key_in_the_last_column_waits_for_its_frame() {
    let mut echo_scene = EchoScene::from_blank_pane(4);
    echo_scene.press(NamedKey::Enter);
    echo_scene.show_settled("$ ");
    echo_scene.type_text("a");
    echo_scene.show_settled("a");
    assert_eq!(echo_scene.read_painted_line(), "$ a|");

    echo_scene.type_text("b");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_wide_character_and_the_keys_after_it_wait_for_their_frame() {
    let mut echo_scene = EchoScene::from_marked_shell();

    echo_scene.type_text("a漢b");

    assert_eq!(echo_scene.read_painted_line(), "$ a|");
}

#[test]
fn a_key_inside_a_line_waits_for_its_frame_and_keeps_the_epoch() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.press(NamedKey::Left);
    assert_eq!(echo_scene.read_painted_line(), "$ a|b");

    echo_scene.type_text("X");
    assert_eq!(echo_scene.read_painted_line(), "$ a|b");

    echo_scene.show_settled("aXb\x08");
    echo_scene.press(NamedKey::Right);
    echo_scene.type_text("c");
    assert_eq!(echo_scene.read_painted_line(), "$ aXbc|");
}

#[test]
fn a_backspace_inside_a_line_waits_for_its_frame() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.press(NamedKey::Left);

    echo_scene.press(NamedKey::Backspace);

    assert_eq!(echo_scene.read_painted_line(), "$ a|b");

    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a");
    echo_scene.show_settled("a 漢\x1b[3D");
    echo_scene.press(NamedKey::Backspace);
    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_cell_that_backspace_clears_is_not_underlined() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.show_settled("ab");

    echo_scene.press(NamedKey::Backspace);
    echo_scene.advance_clock(100);

    assert_eq!(echo_scene.read_painted_line(), "$ a|");
    assert_eq!(echo_scene.read_underlined_text(), "");
}

#[test]
fn a_character_that_a_suggestion_shows_already_keeps_the_look_of_its_cell() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("l");
    echo_scene.show_settled("l\x1b[2ms -la\x1b[0m\x1b[5D");
    let shown_cells = list_cursor_row_cells(&echo_scene.render_snapshot);
    echo_scene.advance_clock(500);

    echo_scene.type_text("s");
    echo_scene.advance_clock(500);

    assert_eq!(echo_scene.read_painted_line(), "$ ls| -la");
    assert_eq!(
        list_cursor_row_cells(&echo_scene.build_painted_snapshot()),
        shown_cells
    );
}

#[test]
fn backspace_and_left_stop_at_the_start_of_the_input_line() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.press(NamedKey::Backspace);
    assert_eq!(echo_scene.read_painted_line(), "$ a|");
    for _ in 0..3 {
        echo_scene.press(NamedKey::Backspace);
    }
    assert_eq!(echo_scene.read_painted_line(), "$ |");
    echo_scene.press(NamedKey::Left);
    assert_eq!(echo_scene.read_painted_line(), "$ |");
}

#[test]
fn a_character_that_a_later_key_replaced_keeps_the_epoch() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.press(NamedKey::Backspace);
    echo_scene.type_text("c");

    echo_scene.show_settled("ab\x08 \x08c");
    echo_scene.type_text("d");

    assert_eq!(echo_scene.read_painted_line(), "$ acd|");
}

#[test]
fn a_key_in_a_cell_that_a_cleared_line_left_blank_has_a_place() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.show_settled("ab");
    echo_scene.press_control('u');
    echo_scene.show_settled("\x08\x08  \x08\x08");

    echo_scene.type_text("x");
    echo_scene.show_taken("x");
    echo_scene.type_text("y");

    assert_eq!(echo_scene.read_painted_line(), "$ xy|");
}

#[test]
fn a_prompt_drawn_again_with_text_after_it_is_no_line_start() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.press_control('l');
    echo_scene.show_settled(&format!("\x1b[H\x1b[2J{PROMPT}ab"));

    echo_scene.press(NamedKey::Backspace);

    assert_eq!(echo_scene.read_painted_line(), "$ a|");
}

#[test]
fn right_at_the_end_of_the_text_leaves_the_cursor_where_it_is() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");

    echo_scene.press(NamedKey::Right);

    assert_eq!(echo_scene.read_painted_line(), "$ ab|");
}

#[test]
fn a_hidden_cursor_gives_a_key_no_place() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.show_output("\x1b[?25l");

    echo_scene.type_text("a");

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn a_canceled_line_is_drawn_again_from_the_next_prompt() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    echo_scene.press_control('c');
    echo_scene.show_settled(&format!("ab^C\r\n{PROMPT}"));

    echo_scene.type_text("l");

    assert_eq!(echo_scene.read_painted_line(), "$ l|");
}

#[test]
fn a_paste_a_mouse_round_and_a_command_each_stop_the_drawing() {
    let paste = IpcRequestKind::Paste {
        pasted_text: String::from("cd"),
        painted_input_pane_moved_by_others_count: 0,
        input_sequence: None,
    };
    for request_kind in [paste, build_mouse_request(), build_command_request()] {
        let mut echo_scene = EchoScene::from_marked_shell();
        echo_scene.type_text("a");
        echo_scene.send(request_kind);

        echo_scene.type_text("b");

        assert_eq!(echo_scene.read_painted_line(), "$ a|");
    }
}

#[test]
fn a_key_after_an_input_that_writes_no_bytes_confirms_the_epoch_with_its_frame() {
    let other_pane_report = build_mouse_report_request(PaneId::new());
    for request_kind in [
        build_mouse_request(),
        build_command_request(),
        other_pane_report,
    ] {
        let mut echo_scene = EchoScene::from_marked_shell();
        echo_scene.send(request_kind);

        echo_scene.type_text("a");
        assert!(echo_scene.is_frame_alone_painted());
        echo_scene.show_taken("a");
        echo_scene.type_text("b");

        assert_eq!(echo_scene.read_painted_line(), "$ ab|");
    }
}

#[test]
fn a_key_after_bytes_of_a_command_or_a_mouse_report_confirms_nothing_before_it_settles() {
    let request_builders: [fn(PaneId) -> IpcRequestKind; 2] =
        [build_write_command_request, build_mouse_report_request];
    for build_request in request_builders {
        let mut echo_scene = EchoScene::from_marked_shell();
        echo_scene.send(build_request(echo_scene.pane_id));

        echo_scene.type_text("s");
        echo_scene.show_taken("s");
        echo_scene.type_text("e");

        assert!(echo_scene.is_frame_alone_painted());
    }
}

#[test]
fn a_pane_keeps_256_unsettled_inputs_and_predicts_again_once_they_settle() {
    let mut echo_scene = EchoScene::from_blank_pane(400);
    for _ in 0..2 {
        echo_scene.press(NamedKey::Enter);
        echo_scene.show_settled(&format!("\r\n{PROMPT}"));
    }
    let typed_text = "a".repeat(256);
    echo_scene.type_text(&typed_text);
    assert_eq!(echo_scene.read_painted_line(), format!("$ {typed_text}|"));

    echo_scene.type_text("b");
    assert!(echo_scene.is_frame_alone_painted());

    echo_scene.show_settled(&format!("{typed_text}b"));
    echo_scene.type_text("c");
    assert_eq!(echo_scene.read_painted_line(), format!("$ {typed_text}bc|"));
}

#[test]
fn a_drawn_character_is_underlined_once_it_waits_80_ms() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("a b");
    echo_scene.advance_clock(79);
    assert_eq!(echo_scene.read_underlined_text(), "");
    assert_eq!(
        echo_scene
            .local_echo
            .compute_next_wakeup(echo_scene.current_time),
        Some(Duration::from_millis(1))
    );

    echo_scene.advance_clock(1);

    assert_eq!(echo_scene.read_underlined_text(), "ab");
    assert_eq!(
        echo_scene
            .local_echo
            .compute_next_wakeup(echo_scene.current_time),
        None
    );
}

#[test]
fn a_round_trip_over_80_ms_underlines_at_once() {
    for (round_trip_ms, underlined_text) in [(80, ""), (81, "a")] {
        let mut echo_scene = EchoScene::from_marked_shell();
        echo_scene.measure_round_trip(round_trip_ms);

        echo_scene.type_text("a");

        assert_eq!(echo_scene.read_underlined_text(), underlined_text);
    }
}

#[test]
fn auto_starts_over_30_ms_and_stops_under_20_ms() {
    let mut echo_scene = EchoScene::from_blank_pane(20);
    echo_scene.local_echo = LocalEcho::new(true, LocalEchoMode::Auto);
    let mut list_sent_numbers = |round_trip_ms: u64| {
        echo_scene.measure_round_trip(round_trip_ms);
        echo_scene.send_key_inputs(vec![build_key_input_for_chord(build_plain_chord('a'))])
    };

    assert_eq!(list_sent_numbers(30), vec![None]);
    // The key before took the number 1 and carried none.
    assert_eq!(list_sent_numbers(31), vec![Some(2)]);
    assert_eq!(list_sent_numbers(20), vec![Some(3)]);
    assert_eq!(list_sent_numbers(19), vec![None]);
}

#[test]
fn a_viewer_that_does_not_predict_changes_no_request() {
    for (is_remote_session, local_echo_mode) in [
        (true, LocalEchoMode::Never),
        (true, LocalEchoMode::Auto),
        (false, LocalEchoMode::Always),
    ] {
        let mut echo_scene = EchoScene::from_blank_pane(20);
        echo_scene.local_echo = LocalEcho::new(is_remote_session, local_echo_mode);
        let keyboard = IpcRequestKind::Keyboard {
            key_inputs: vec![build_key_input_for_chord(build_plain_chord('a'))],
            painted_input_pane_moved_by_others_count: 0,
        };
        for request_kind in [keyboard, build_mouse_request(), build_command_request()] {
            assert_eq!(echo_scene.send(request_kind.clone()), request_kind);
        }
    }
}

#[test]
fn every_input_that_writes_bytes_takes_the_next_number() {
    let mut echo_scene = EchoScene::from_blank_pane(20);
    let key_press = build_key_input_for_chord(build_plain_chord('a'));
    let key_release = KeyInput {
        key_event_kind: KeyEventKind::Release,
        ..key_press.clone()
    };

    assert_eq!(
        echo_scene.send_key_inputs(vec![key_press.clone(), key_release, key_press.clone()]),
        vec![Some(1), None, Some(2)]
    );
    assert_eq!(
        echo_scene.send(IpcRequestKind::Paste {
            pasted_text: String::from("cd"),
            painted_input_pane_moved_by_others_count: 7,
            input_sequence: None,
        }),
        IpcRequestKind::Paste {
            pasted_text: String::from("cd"),
            painted_input_pane_moved_by_others_count: 7,
            input_sequence: NonZeroU64::new(3),
        }
    );
    let IpcRequestKind::Mouse(actions) = build_mouse_request() else {
        panic!("the fixture is a mouse round");
    };
    assert_eq!(
        echo_scene.send(IpcRequestKind::Mouse(actions.clone())),
        IpcRequestKind::NumberedMouse {
            actions,
            input_sequence: NonZeroU64::new(4).expect("4 is not 0"),
        }
    );
    let command_request = build_command_request();
    assert_eq!(echo_scene.send(command_request.clone()), command_request);
    assert_eq!(echo_scene.send_key_inputs(vec![key_press]), vec![Some(6)]);
}

#[test]
fn the_heartbeat_measures_while_no_measurement_waits() {
    let mut local_echo = LocalEcho::new(true, LocalEchoMode::Auto);
    let sent_at = Instant::now();
    assert_eq!(
        local_echo.build_heartbeat_request(),
        IpcRequestKind::MeasureRoundTrip
    );

    local_echo.record_request(&mut IpcRequestKind::MeasureRoundTrip, 9, sent_at);
    assert_eq!(local_echo.build_heartbeat_request(), IpcRequestKind::Ping);
    local_echo.take_round_trip_answer(8, sent_at + Duration::from_millis(40), None);
    assert_eq!(local_echo.build_heartbeat_request(), IpcRequestKind::Ping);
    assert_eq!(local_echo.round_trip_duration, None);

    local_echo.take_round_trip_answer(9, sent_at + Duration::from_millis(40), None);
    assert_eq!(
        local_echo.build_heartbeat_request(),
        IpcRequestKind::MeasureRoundTrip
    );
    assert_eq!(
        local_echo.round_trip_duration,
        Some(Duration::from_millis(40))
    );
}

#[test]
fn only_a_session_on_another_machine_measures_the_round_trip_also_with_never() {
    for local_echo_mode in [
        LocalEchoMode::Never,
        LocalEchoMode::Auto,
        LocalEchoMode::Always,
    ] {
        assert_eq!(
            LocalEcho::new(true, local_echo_mode).build_heartbeat_request(),
            IpcRequestKind::MeasureRoundTrip
        );
        assert_eq!(
            LocalEcho::new(false, local_echo_mode).build_heartbeat_request(),
            IpcRequestKind::Ping
        );
    }
}

#[test]
fn a_new_connection_counts_from_the_start_and_draws_nothing_old() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");

    echo_scene.local_echo.reset_connection();

    assert!(echo_scene.is_frame_alone_painted());
    let key_press = build_key_input_for_chord(build_plain_chord('a'));
    assert_eq!(echo_scene.send_key_inputs(vec![key_press]), vec![Some(1)]);
}

#[test]
fn never_takes_the_drawn_text_away_at_once() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("ab");
    assert_eq!(echo_scene.read_painted_line(), "$ ab|");

    echo_scene
        .local_echo
        .set_local_echo_mode(LocalEchoMode::Never, None);

    assert!(echo_scene.is_frame_alone_painted());
}

#[test]
fn an_echoed_snapshot_changes_the_predicted_cells_and_the_cursor_alone() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.show_output("\x1b[44m \x1b[0m\x08");
    let frame_snapshot = echo_scene.render_snapshot.clone();
    echo_scene.type_text("a");
    let predicted_echo = echo_scene
        .local_echo
        .build_predicted_echo(echo_scene.current_time)
        .expect("the key is drawn");

    let mut echoed_snapshot = predicted_echo
        .build_echoed_snapshot(&frame_snapshot)
        .expect("the snapshot shows the pane");

    let echoed_cells = list_cursor_row_cells(&echoed_snapshot);
    let mut expected_cells = list_cursor_row_cells(&frame_snapshot);
    let covered_style = expected_cells[2].get_style();
    expected_cells[2] = Cell::from_character('a', 1, covered_style);
    assert_eq!(echoed_cells, expected_cells);
    assert_eq!(read_cursor_line(&echoed_snapshot), "$ a|");
    let frame_pane = &frame_snapshot.pane_snapshots[0];
    let echoed_pane = &mut echoed_snapshot.pane_snapshots[0];
    echoed_pane.cursor_snapshot = frame_pane.cursor_snapshot;
    echoed_pane.terminal_grid_view = frame_pane.terminal_grid_view.clone();
    assert_eq!(echoed_snapshot, frame_snapshot);

    let mut other_snapshot = frame_snapshot;
    other_snapshot.pane_snapshots[0].pane_id = PaneId::new();
    assert_eq!(predicted_echo.build_echoed_snapshot(&other_snapshot), None);
}

fn build_mouse_request() -> IpcRequestKind {
    IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
        pane_id: PaneId::new(),
        is_scrolling_up: true,
        scroll_line_count: 3,
    }])
}

/// A left click that the program in `pane_id` gets as a mouse report.
fn build_mouse_report_request(pane_id: PaneId) -> IpcRequestKind {
    IpcRequestKind::Mouse(vec![WireMouseAction::Forward {
        pane_id,
        mouse_kind: MouseKind::Press(MouseButton::Left),
        modifier_flags: BindingModifierFlags::NONE,
        pane_local_cell: Point { column: 0, row: 0 },
    }])
}

/// A command that writes `sudo x` and Enter to `pane_id`.
fn build_write_command_request(pane_id: PaneId) -> IpcRequestKind {
    build_key_binding_request(Command::WriteToPane(WriteToPaneArgs {
        pane_id: Some(pane_id),
        pane_input_bytes: b"sudo x\r".to_vec(),
    }))
}

fn build_command_request() -> IpcRequestKind {
    build_key_binding_request(Command::NewTab(NewTabArgs::default()))
}

fn build_key_binding_request(command: Command) -> IpcRequestKind {
    IpcRequestKind::SubmitCommand {
        command_envelope: Box::new(CommandEnvelope::from_parts(
            CommandId::new(),
            CommandSource::KeyBinding {
                client_id: ClientId::new(),
            },
            command,
        )),
        fired_action: None,
    }
}

#[test]
fn hidden_text_taken_before_a_marked_prompt_is_never_drawn() {
    // A shortcut of the shell asks, and reads a line or four keys.
    for (hidden_text, is_ended_by_enter) in [("hunter2", true), ("1234", false)] {
        let mut echo_scene = EchoScene::from_marked_shell();
        echo_scene.press_control('g');
        echo_scene.show_settled("\r\nPassword:");
        echo_scene.type_text(hidden_text);
        if is_ended_by_enter {
            echo_scene.press(NamedKey::Enter);
        }
        assert!(echo_scene.is_frame_alone_painted());

        echo_scene.show_taken(&format!("\r\n{PROMPT}"));
        assert!(echo_scene.is_frame_alone_painted());
        echo_scene.show_output("");
        assert!(echo_scene.is_frame_alone_painted());

        echo_scene.show_settled("");
        echo_scene.type_text("l");
        assert_eq!(echo_scene.read_painted_line(), "$ l|");
    }
}

#[test]
fn hidden_text_at_a_question_after_marked_keys_is_never_drawn() {
    let mut echo_scene = EchoScene::from_marked_shell();
    echo_scene.type_text("y");
    echo_scene.show_settled("y");
    echo_scene.show_output("\r\nPassword:");
    echo_scene.type_text("hunter2");
    echo_scene.press(NamedKey::Enter);

    echo_scene.show_taken(&format!("\r\n{PROMPT}"));

    assert!(echo_scene.is_frame_alone_painted());
    assert_eq!(echo_scene.read_painted_line(), "$ |");
}
