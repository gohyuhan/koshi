//! Typed text drawn before the session's frame arrives.
//!
//! [`LocalEcho`] watches every request the viewer sends and every frame it
//! reads. For a session on another machine it predicts what each typed key
//! shows in the pane that takes the keys, and gives the paint a
//! [`PredictedEcho`] to draw over the session's frame. It changes no frame, no
//! scrollback, no selection and no copy.
//!
//! # When the viewer predicts
//!
//! The `local-echo` setting decides. `never` predicts nothing, and `always`
//! predicts at every round trip. `auto` starts once a measured round trip is
//! over 30 ms and stops once one is under 20 ms. The heartbeat of the
//! attachment loop measures it: the heartbeat request is `MeasureRoundTrip`,
//! and the time until its answer is the round trip. A session on this machine is never predicted or measured.
//!
//! While the viewer predicts, each key that writes bytes to a pane, each paste
//! and each mouse round carries an input number, counted from 1 on each
//! connection. A submitted command takes a number and carries none. So does an
//! input sent while the viewer does not predict, when it can write bytes to the
//! pane that takes the keys.
//!
//! # What is predicted
//!
//! A key that writes one character one cell wide, Backspace, and an unmodified
//! Left or Right arrow. Each prediction starts at the cursor the one before it
//! left, or at the cursor of the frame. Every other key, a paste, a mouse report
//! to the pane that takes the keys, and a `WriteToPane` command have an unknown
//! effect: the keys after one have no place until a frame shows a state in which
//! every input the pane took is settled, that input included. The inputs sent
//! before the viewer began to predict count as one such input. With no such
//! input, the first key has its place in the frame the viewer read last.
//!
//! Any other command and mouse round writes no bytes to that pane. The keys after
//! it have places.
//!
//! A character has a place only where its cell and the next one are blank, or
//! where its cell shows that character already. Example: `X` typed inside
//! `ab|cd` has no place, and it shows with the session's frame.
//!
//! # When a prediction is drawn
//!
//! Predictions belong to numbered epochs, and a prediction is drawn once its
//! epoch is confirmed. The first frame of the pane that takes the keys, every
//! input that is not a predicted key, a refuted prediction, a dropped input
//! request, and a pane of a new size or scroll offset each begin an epoch. A
//! frame confirms an epoch:
//!
//! - by a glyph: it shows the predicted character of an input the pane took, in
//!   a cell that showed another character when the key was typed, and the cursor
//!   is where that key or a later one the pane took leaves it. A space and a
//!   Backspace confirm nothing;
//! - by a prompt: its `prompt_input_sequence` is at or past the input that began
//!   the epoch, and the shell was at its prompt when that input was sent.
//!   Example: `sudo x` and Enter typed while `sleep 5` runs begin an epoch that
//!   the prompt after `sleep` does not confirm. A prompt confirms only the keys
//!   the pane took after it: a key the pane took before the prompt, in an epoch
//!   not confirmed until then, is never drawn, and the keys after it have no
//!   place until every input the pane took is settled. Example: a shell shortcut
//!   reads the hidden line `hunter2` and Enter, and the shell prints its prompt.
//!   `hunter2` is not drawn.
//!
//! A frame refutes a prediction when its input is settled and its cell shows
//! something else, or the cursor is at none of the places the predictions from
//! the newest settled input to the newest taken one name. Then every
//! prediction loses its place.
//!
//! A frame takes back the confirmation of every epoch when the program changed
//! the input line with no input: since a frame in which every taken input was
//! settled, the pane took no input, and the cursor moved or the text before it
//! in its row changed. Example: a program shows `y`, and prints `Password:` one
//! second later. The keys typed after that are not drawn.
//!
//! A frame in which every input the pane took is settled is the state the keys
//! after them start from: each frame like it predicts those keys again from its
//! own cursor. Example: `l` typed before a slow prompt is printed has its place
//! at column 0, and after `$ ` in the frame that shows the prompt.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use koshi_config::types::LocalEchoMode;
use koshi_core::command::Command;
use koshi_core::display_width::compute_character_display_width;
use koshi_core::geometry::Point;
use koshi_core::ids::PaneId;
use koshi_core::key::{ExtendedKeysMode, KeyInput};
use koshi_input::keyboard::encode_key_input;
use koshi_ipc::protocol::{IpcRequestKind, WireMouseAction};
use koshi_renderer::snapshot::{CursorSnapshot, GridView, RenderSnapshot};
use koshi_runtime::runtime::painted_update::ReceivedPaintedFrame;
use koshi_terminal::grid::row_snapshot::RowSnapshot;
use koshi_terminal::grid::state::Cell;
use koshi_terminal::style::UnderlineStyle;

/// The round trip over which `local-echo "auto"` starts to predict.
const PREDICTION_START_ROUND_TRIP_DURATION: Duration = Duration::from_millis(30);

/// The round trip under which `local-echo "auto"` stops predicting.
const PREDICTION_STOP_ROUND_TRIP_DURATION: Duration = Duration::from_millis(20);

/// The wait after which a drawn character is underlined, and the round trip
/// over which one is underlined at once.
const UNDERLINE_WAIT_DURATION: Duration = Duration::from_millis(80);

/// The most unsettled inputs a pane keeps.
const MAX_UNSETTLED_INPUT_COUNT: usize = 256;

/// The control bytes that end a shell's input line or hand the terminal to
/// another program: Ctrl-C, Ctrl-D, line feed, carriage return, Ctrl-O, Ctrl-Z
/// and Ctrl-\\.
const LINE_ENDING_BYTES: [u8; 7] = [0x03, 0x04, b'\n', b'\r', 0x0f, 0x1a, 0x1c];

/// The predictions of one attachment.
pub(super) struct LocalEcho {
    /// Whether the session runs on another machine.
    is_remote_session: bool,
    /// The `local-echo` setting.
    local_echo_mode: LocalEchoMode,
    /// The last round trip measured on this connection.
    round_trip_duration: Option<Duration>,
    /// The `request_id` of the round trip request that waits for its answer,
    /// and when it was sent.
    waiting_round_trip_request: Option<(u64, Instant)>,
    /// The number of the newest input on this connection, `0` before the first.
    /// While the viewer does not predict, one request that can write bytes to
    /// the pane that takes the keys takes one number.
    last_input_sequence: u64,
    /// Where the keys go, as the newest frame of this connection names it, or
    /// `None` before the first.
    input_target: Option<InputTarget>,
    /// The predictions in the pane that takes the keys, or `None` while the
    /// viewer does not predict.
    pane_echo: Option<PaneEcho>,
}

impl LocalEcho {
    /// The predictions of an attachment that has sent nothing.
    pub(super) fn new(is_remote_session: bool, local_echo_mode: LocalEchoMode) -> Self {
        let mut local_echo = LocalEcho {
            is_remote_session,
            local_echo_mode,
            round_trip_duration: None,
            waiting_round_trip_request: None,
            last_input_sequence: 0,
            input_target: None,
            pane_echo: None,
        };
        local_echo.update_prediction_state(None);
        local_echo
    }

    /// Follow the `local-echo` setting. `newest_render_snapshot` is the newest
    /// complete frame, or `None` before the first and while no link stands.
    pub(super) fn set_local_echo_mode(
        &mut self,
        local_echo_mode: LocalEchoMode,
        newest_render_snapshot: Option<&RenderSnapshot>,
    ) {
        self.local_echo_mode = local_echo_mode;
        self.update_prediction_state(newest_render_snapshot);
    }

    /// Forget the numbers, the round trip and the predictions of the connection
    /// that ended.
    pub(super) fn reset_connection(&mut self) {
        self.round_trip_duration = None;
        self.waiting_round_trip_request = None;
        self.last_input_sequence = 0;
        self.input_target = None;
        self.pane_echo = None;
        self.update_prediction_state(None);
    }

    /// The request the next heartbeat sends: `MeasureRoundTrip` when the session
    /// runs on another machine and no measurement waits for its answer, and else
    /// `Ping`.
    pub(super) fn build_heartbeat_request(&self) -> IpcRequestKind {
        if self.is_remote_session && self.waiting_round_trip_request.is_none() {
            IpcRequestKind::MeasureRoundTrip
        } else {
            IpcRequestKind::Ping
        }
    }

    /// The last round trip measured on this connection, or zero before the
    /// first.
    pub(super) fn get_round_trip_duration(&self) -> Duration {
        self.round_trip_duration.unwrap_or_default()
    }

    /// Take the answer to the round trip request `request_id`, read at
    /// `answered_at`. An answer to any other request changes nothing.
    /// `newest_render_snapshot` is the newest complete frame, or `None` before
    /// the first.
    pub(super) fn take_round_trip_answer(
        &mut self,
        request_id: u64,
        answered_at: Instant,
        newest_render_snapshot: Option<&RenderSnapshot>,
    ) {
        let Some((waiting_request_id, sent_at)) = self.waiting_round_trip_request else {
            return;
        };
        if waiting_request_id != request_id {
            return;
        }
        self.waiting_round_trip_request = None;
        self.round_trip_duration = Some(answered_at.saturating_duration_since(sent_at));
        self.update_prediction_state(newest_render_snapshot);
    }

    /// Start or stop predicting, as the setting and the round trip say. A start
    /// reads `newest_render_snapshot` when it shows the pane that takes the keys
    /// on this connection. When an input went up on this connection before the
    /// start, the first key waits until the pane settled it.
    fn update_prediction_state(&mut self, newest_render_snapshot: Option<&RenderSnapshot>) {
        let is_predicting = self.pane_echo.is_some();
        let should_predict = self.is_remote_session
            && match self.local_echo_mode {
                LocalEchoMode::Never => false,
                LocalEchoMode::Always => true,
                LocalEchoMode::Auto => {
                    self.round_trip_duration.is_some_and(|round_trip_duration| {
                        round_trip_duration > PREDICTION_START_ROUND_TRIP_DURATION
                            || (is_predicting
                                && round_trip_duration >= PREDICTION_STOP_ROUND_TRIP_DURATION)
                    })
                }
            };
        if !should_predict {
            self.pane_echo = None;
        } else if !is_predicting {
            // With no input sent, the number `0` is settled in every frame.
            let mut pane_echo = PaneEcho::new(self.last_input_sequence);
            pane_echo.record_input(
                self.last_input_sequence,
                InputEffect::Unknown { can_end_line: true },
                Instant::now(),
            );
            self.pane_echo = Some(pane_echo);
            let typed_pane_render_snapshot = newest_render_snapshot.filter(|render_snapshot| {
                self.input_target.is_some_and(|input_target| {
                    input_target.typed_pane_id == render_snapshot.client_snapshot.typed_pane_id
                })
            });
            if let Some(render_snapshot) = typed_pane_render_snapshot {
                self.take_render_snapshot(render_snapshot);
            }
        }
    }

    /// The number of the next input.
    fn assign_input_sequence(&mut self) -> NonZeroU64 {
        self.last_input_sequence += 1;
        NonZeroU64::new(self.last_input_sequence).expect("the number is at least 1")
    }

    /// Note `request_kind`, which goes up as `request_id` at `sent_at`: number
    /// the inputs it carries and predict them while the viewer predicts.
    ///
    /// A key that writes no bytes to a pane with no keyboard flags, such as a
    /// release or Shift alone, gets no number. A `Mouse` round becomes a
    /// `NumberedMouse` round.
    pub(super) fn record_request(
        &mut self,
        request_kind: &mut IpcRequestKind,
        request_id: u64,
        sent_at: Instant,
    ) {
        if matches!(request_kind, IpcRequestKind::MeasureRoundTrip) {
            self.waiting_round_trip_request = Some((request_id, sent_at));
        }
        if self.pane_echo.is_none() {
            let can_write_bytes = match request_kind {
                IpcRequestKind::Keyboard { .. } | IpcRequestKind::Paste { .. } => true,
                IpcRequestKind::Mouse(mouse_actions) => self.has_typed_pane_report(mouse_actions),
                IpcRequestKind::SubmitCommand {
                    command_envelope, ..
                } => matches!(command_envelope.command, Command::WriteToPane(_)),
                _ => false,
            };
            if can_write_bytes {
                self.last_input_sequence += 1;
            }
            return;
        }
        match request_kind {
            IpcRequestKind::Keyboard { key_inputs, .. } => {
                for key_input in key_inputs {
                    if let Some(input_effect) = find_input_effect(key_input) {
                        key_input.input_sequence = Some(self.record_input(input_effect, sent_at));
                    }
                }
            }
            IpcRequestKind::Paste { input_sequence, .. } => {
                *input_sequence =
                    Some(self.record_input(InputEffect::Unknown { can_end_line: true }, sent_at));
            }
            IpcRequestKind::Mouse(mouse_actions) => {
                let actions = std::mem::take(mouse_actions);
                let input_effect = if self.has_typed_pane_report(&actions) {
                    InputEffect::Unknown {
                        can_end_line: false,
                    }
                } else {
                    InputEffect::NoBytes
                };
                *request_kind = IpcRequestKind::NumberedMouse {
                    actions,
                    input_sequence: self.record_input(input_effect, sent_at),
                };
            }
            IpcRequestKind::SubmitCommand {
                command_envelope, ..
            } => {
                let input_effect = match command_envelope.command {
                    Command::WriteToPane(_) => InputEffect::Unknown { can_end_line: true },
                    _ => InputEffect::NoBytes,
                };
                self.record_input(input_effect, sent_at);
            }
            _ => {}
        }
    }

    /// Whether the program of the pane that takes the keys gets bytes from one of
    /// `mouse_actions`. While no frame names that pane, every pane counts as it.
    fn has_typed_pane_report(&self, mouse_actions: &[WireMouseAction]) -> bool {
        let typed_pane_id = self
            .input_target
            .and_then(|input_target| input_target.typed_pane_id);
        mouse_actions
            .iter()
            .filter_map(find_reported_pane_id)
            .any(|reported_pane_id| {
                typed_pane_id.is_none_or(|typed_pane_id| typed_pane_id == reported_pane_id)
            })
    }

    /// Number one input and give it to the pane's predictions.
    fn record_input(&mut self, input_effect: InputEffect, sent_at: Instant) -> NonZeroU64 {
        let input_sequence = self.assign_input_sequence();
        if let Some(pane_echo) = &mut self.pane_echo {
            pane_echo.record_input(input_sequence.get(), input_effect, sent_at);
        }
        input_sequence
    }

    /// Take the input numbers of a painted frame the viewer read, and where that
    /// frame says the keys go, whether or not the viewer draws it. A frame that
    /// names another pane as the one that takes the keys, or that counts a new
    /// dropped input request or a new refusal, drops every prediction.
    pub(super) fn take_frame_numbers(&mut self, received_painted_frame: &ReceivedPaintedFrame) {
        let painted_frame = &received_painted_frame.painted_frame;
        let frame_client = &painted_frame.client_snapshot;
        let frame_input_target = InputTarget {
            typed_pane_id: frame_client.typed_pane_id,
            dropped_input_request_count: frame_client.dropped_input_request_count,
            input_refusal_count: frame_client.input_refusal_count,
        };
        let last_input_target = self.input_target.replace(frame_input_target);
        let Some(pane_echo) = &mut self.pane_echo else {
            return;
        };
        match last_input_target {
            Some(input_target) if input_target.typed_pane_id != frame_client.typed_pane_id => {
                pane_echo.move_to_other_pane(self.last_input_sequence);
            }
            Some(input_target) if input_target != frame_input_target => {
                pane_echo.drop_predictions(self.last_input_sequence);
            }
            _ => {}
        }
        let Some(frame_pane) = painted_frame
            .pane_snapshots
            .iter()
            .find(|frame_pane| Some(frame_pane.pane_id) == frame_client.typed_pane_id)
        else {
            return;
        };
        if let Some(settled_input_sequence) = frame_pane.settled_input_sequence {
            pane_echo.settled_input_sequence = pane_echo
                .settled_input_sequence
                .max(settled_input_sequence.get());
        }
        pane_echo.taken_input_sequence = pane_echo
            .taken_input_sequence
            .max(pane_echo.settled_input_sequence)
            .max(frame_pane.taken_input_sequence.map_or(0, NonZeroU64::get));
        if let Some(prompt_input_sequence) = frame_pane.prompt_input_sequence {
            pane_echo.unread_prompt_input_sequence = Some(prompt_input_sequence.get());
        }
    }

    /// Check every prediction against `render_snapshot`, the newest complete
    /// frame, and predict the keys that had no place from it.
    pub(super) fn take_render_snapshot(&mut self, render_snapshot: &RenderSnapshot) {
        let Some(pane_echo) = &mut self.pane_echo else {
            return;
        };
        let typed_pane_id = render_snapshot.client_snapshot.typed_pane_id;
        let typed_pane_view = render_snapshot
            .pane_snapshots
            .iter()
            .find(|pane_snapshot| Some(pane_snapshot.pane_id) == typed_pane_id)
            .and_then(|pane_snapshot| {
                Some(TypedPaneView {
                    terminal_grid_view: pane_snapshot.terminal_grid_view.clone()?,
                    cursor_snapshot: pane_snapshot.cursor_snapshot,
                })
            });
        pane_echo.take_typed_pane_view(typed_pane_view, self.last_input_sequence);
    }

    /// What a paint at `current_time` draws over the session's frame, or `None`
    /// with no prediction to draw.
    pub(super) fn build_predicted_echo(&self, current_time: Instant) -> Option<PredictedEcho> {
        let pane_echo = self.pane_echo.as_ref()?;
        let pane_id = self.input_target?.typed_pane_id?;
        let mut predicted_echo: Option<PredictedEcho> = None;
        for (unsettled_input, prediction) in pane_echo.list_drawn_predictions() {
            let predicted_echo = predicted_echo.get_or_insert_with(|| PredictedEcho {
                pane_id,
                echo_cell_by_column: BTreeMap::new(),
                cursor_cell: prediction.cursor_cell,
            });
            predicted_echo.cursor_cell = prediction.cursor_cell;
            let Some(predicted_glyph) = prediction.predicted_glyph else {
                continue;
            };
            let echo_cell = EchoCell {
                character: predicted_glyph.character,
                is_underlined: predicted_glyph.character != ' '
                    && self.compute_underline_wait(unsettled_input.sent_at, current_time)
                        == Duration::ZERO,
            };
            predicted_echo
                .echo_cell_by_column
                .insert(predicted_glyph.cell.column, echo_cell);
        }
        predicted_echo
    }

    /// How long after `current_time` a drawn character is underlined whose key
    /// was sent at `sent_at`: zero when the round trip is over 80 ms, or the key
    /// waits 80 ms already.
    fn compute_underline_wait(&self, sent_at: Instant, current_time: Instant) -> Duration {
        if self
            .round_trip_duration
            .is_some_and(|round_trip_duration| round_trip_duration > UNDERLINE_WAIT_DURATION)
        {
            return Duration::ZERO;
        }
        UNDERLINE_WAIT_DURATION.saturating_sub(current_time.saturating_duration_since(sent_at))
    }

    /// How long after `current_time` the next drawn character is underlined, or
    /// `None` when none waits for it.
    pub(super) fn compute_next_wakeup(&self, current_time: Instant) -> Option<Duration> {
        self.pane_echo
            .as_ref()?
            .list_drawn_predictions()
            .filter(|(_, prediction)| {
                prediction
                    .predicted_glyph
                    .is_some_and(|predicted_glyph| predicted_glyph.character != ' ')
            })
            .map(|(unsettled_input, _)| {
                self.compute_underline_wait(unsettled_input.sent_at, current_time)
            })
            .find(|underline_wait| *underline_wait > Duration::ZERO)
    }
}

/// What a sent input does to the pane that takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputEffect {
    /// Shows one character one cell wide at the cursor.
    Print(char),
    /// Clears the cell before the cursor.
    Backspace,
    /// Moves the cursor one cell left.
    MoveLeft,
    /// Moves the cursor one cell right.
    MoveRight,
    /// Not known.
    Unknown {
        /// Whether the input can end the shell's input line.
        can_end_line: bool,
    },
    /// Writes no bytes to that pane. The keys after it can go to another pane.
    NoBytes,
}

/// Take the input numbers out of `request_kind`, a request that goes up again:
/// each key, a paste and a mouse round carry none, as before
/// [`LocalEcho::record_request`] saw them.
pub(super) fn remove_input_numbers(request_kind: &mut IpcRequestKind) {
    match request_kind {
        IpcRequestKind::Keyboard { key_inputs, .. } => {
            for key_input in key_inputs {
                key_input.input_sequence = None;
            }
        }
        IpcRequestKind::Paste { input_sequence, .. } => *input_sequence = None,
        IpcRequestKind::NumberedMouse { actions, .. } => {
            *request_kind = IpcRequestKind::Mouse(std::mem::take(actions));
        }
        _ => {}
    }
}

/// The effect of `key_input`, read from the bytes a pane with no keyboard flags
/// gets for it, or `None` for a key that writes none.
fn find_input_effect(key_input: &KeyInput) -> Option<InputEffect> {
    let key_bytes = encode_key_input(key_input, 0, false, ExtendedKeysMode::OnRequest);
    match key_bytes.as_slice() {
        [] => None,
        [0x7f] => Some(InputEffect::Backspace),
        b"\x1b[D" => Some(InputEffect::MoveLeft),
        b"\x1b[C" => Some(InputEffect::MoveRight),
        key_bytes => Some(match find_narrow_character(key_bytes) {
            Some(character) => InputEffect::Print(character),
            None => InputEffect::Unknown {
                can_end_line: key_bytes
                    .iter()
                    .any(|key_byte| LINE_ENDING_BYTES.contains(key_byte)),
            },
        }),
    }
}

/// The pane whose program gets a mouse report or arrow keys from
/// `mouse_action`, or `None` when no program gets bytes from it.
fn find_reported_pane_id(mouse_action: &WireMouseAction) -> Option<PaneId> {
    match mouse_action {
        WireMouseAction::Forward { pane_id, .. }
        | WireMouseAction::AlternateScrollArrows { pane_id, .. } => Some(*pane_id),
        WireMouseAction::Scroll { .. }
        | WireMouseAction::Resize { .. }
        | WireMouseAction::Command(_)
        | WireMouseAction::MoveFloatingPane { .. } => None,
    }
}

/// The character `key_bytes` hold, when they hold exactly one and it takes one
/// cell.
fn find_narrow_character(key_bytes: &[u8]) -> Option<char> {
    let mut characters = std::str::from_utf8(key_bytes).ok()?.chars();
    let character = characters.next()?;
    let is_narrow =
        characters.next().is_none() && compute_character_display_width(character) == Some(1);
    is_narrow.then_some(character)
}

/// Where the keys go, as one frame names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputTarget {
    /// The pane that takes the keys.
    typed_pane_id: Option<PaneId>,
    /// How many key and paste requests the session dropped.
    dropped_input_request_count: u64,
    /// How many times the session refused the client's input.
    input_refusal_count: u64,
}

/// The content of the pane that takes the keys, as the newest complete frame
/// shows it.
struct TypedPaneView {
    terminal_grid_view: GridView,
    cursor_snapshot: CursorSnapshot,
}

impl TypedPaneView {
    /// The cell the cursor is on, or `None` while the program hides it.
    fn find_cursor_cell(&self) -> Option<Point> {
        self.cursor_snapshot.is_visible.then_some(Point {
            column: self.cursor_snapshot.column_index,
            row: self.cursor_snapshot.row_index,
        })
    }

    /// The character `cell` shows, or `None` for a cell past the grid, half of a
    /// wide character, and a cell with combining marks or an image.
    fn find_shown_character(&self, cell: Point) -> Option<char> {
        find_plain_character(self.terminal_grid_view.get_cell(cell.row, cell.column)?)
    }

    /// Whether `other_view` has another size or another scroll offset.
    fn has_other_geometry(&self, other_view: &TypedPaneView) -> bool {
        self.terminal_grid_view.get_view_dimensions()
            != other_view.terminal_grid_view.get_view_dimensions()
            || self.terminal_grid_view.view_row_offset
                != other_view.terminal_grid_view.view_row_offset
    }
}

/// The character of `grid_cell` when it is one cell wide and carries neither
/// combining marks nor an image placeholder.
fn find_plain_character(grid_cell: &Cell) -> Option<char> {
    let is_plain = grid_cell.get_display_width() == 1
        && grid_cell.list_combining_characters().is_empty()
        && !grid_cell.has_image_placeholder();
    is_plain.then(|| grid_cell.get_character())
}

/// Whether two rows show the same characters before `column_index`.
fn has_same_text_before(
    row_snapshot: &Arc<RowSnapshot>,
    other_row_snapshot: &Arc<RowSnapshot>,
    column_index: u16,
) -> bool {
    let list_characters = |row_snapshot: &Arc<RowSnapshot>| -> Vec<char> {
        row_snapshot
            .list_row_cells()
            .iter()
            .take(usize::from(column_index))
            .map(Cell::get_character)
            .collect()
    };
    Arc::ptr_eq(row_snapshot, other_row_snapshot)
        || list_characters(row_snapshot) == list_characters(other_row_snapshot)
}

/// One numbered input that no frame has shown as settled.
struct UnsettledInput {
    input_sequence: u64,
    input_effect: InputEffect,
    /// The epoch its prediction belongs to.
    epoch_number: u64,
    sent_at: Instant,
    /// What it shows, or `None` while it has no place. No input after one with
    /// no place has a place.
    prediction: Option<Prediction>,
}

/// What one key shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Prediction {
    /// The cell the key changes, or `None` for a key that moves the cursor
    /// alone.
    predicted_glyph: Option<PredictedGlyph>,
    /// Where the cursor is after the key.
    cursor_cell: Point,
}

/// One cell a key changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PredictedGlyph {
    cell: Point,
    character: char,
    /// Whether a frame that shows it confirms its epoch: the character is no
    /// space, and the cell showed another one when the key was predicted.
    can_confirm_epoch: bool,
}

/// Where the pane took its next key, in a frame in which every input the pane
/// took was settled.
struct SettledPlace {
    /// The newest input the pane took.
    input_sequence: u64,
    cursor_cell: Point,
    /// The cursor's row.
    row_snapshot: Arc<RowSnapshot>,
}

/// The predictions that a frame confirms or refutes together.
struct PredictionEpoch {
    /// Counted from 1.
    epoch_number: u64,
    /// The input that began the epoch, or the newest one sent when a frame
    /// began it.
    start_input_sequence: u64,
    /// Whether the shell was at its prompt when the epoch began.
    can_prompt_confirm: bool,
}

/// The predictions in the pane that takes the keys.
struct PaneEcho {
    /// The pane's content, or `None` while no frame shows it.
    typed_pane_view: Option<TypedPaneView>,
    /// The inputs above `settled_input_sequence`, oldest first, at most
    /// [`MAX_UNSETTLED_INPUT_COUNT`].
    unsettled_inputs: VecDeque<UnsettledInput>,
    /// The character that the newest prediction in each cell shows there.
    predicted_character_by_cell: HashMap<Point, char>,
    /// The newest input the pane took, `0` before the first.
    taken_input_sequence: u64,
    /// The newest input the pane took at least 50 ms before a frame, `0` before
    /// the first.
    settled_input_sequence: u64,
    /// The last place in which every input the pane took was settled, or `None`
    /// while no frame of this size and scroll offset showed one.
    settled_place: Option<SettledPlace>,
    /// The epoch of the next input.
    epoch: PredictionEpoch,
    /// The newest epoch a frame confirmed, `0` while none is.
    confirmed_epoch_number: u64,
    /// The newest input that could end the shell's input line.
    line_end_input_sequence: u64,
    /// The `prompt_input_sequence` of a frame not checked yet.
    unread_prompt_input_sequence: Option<u64>,
    /// The last `prompt_input_sequence` checked, or `None` before the first.
    prompt_input_sequence: Option<u64>,
    /// Where the shell's input line starts. Backspace and Left leave the
    /// cursor there. `None` while no frame showed an empty line.
    line_start_cell: Option<Point>,
}

impl PaneEcho {
    /// The predictions of a pane that no frame showed yet, with no epoch
    /// confirmed. `last_input_sequence` is the newest input sent, `0` for none.
    fn new(last_input_sequence: u64) -> Self {
        PaneEcho {
            typed_pane_view: None,
            unsettled_inputs: VecDeque::new(),
            predicted_character_by_cell: HashMap::new(),
            taken_input_sequence: 0,
            settled_input_sequence: 0,
            settled_place: None,
            epoch: PredictionEpoch {
                epoch_number: 1,
                start_input_sequence: last_input_sequence,
                can_prompt_confirm: false,
            },
            confirmed_epoch_number: 0,
            line_end_input_sequence: last_input_sequence,
            unread_prompt_input_sequence: None,
            prompt_input_sequence: None,
            line_start_cell: None,
        }
    }

    /// Start over in the pane that takes the keys now. The inputs that the pane
    /// before took leave. Every other input stays, with no place.
    /// `last_input_sequence` is the newest input sent.
    fn move_to_other_pane(&mut self, last_input_sequence: u64) {
        let mut pane_echo = PaneEcho::new(last_input_sequence);
        pane_echo.unsettled_inputs = std::mem::take(&mut self.unsettled_inputs);
        pane_echo
            .unsettled_inputs
            .retain(|unsettled_input| unsettled_input.input_sequence > self.taken_input_sequence);
        pane_echo.drop_predictions(last_input_sequence);
        *self = pane_echo;
    }

    /// Take the place of every input, and move each one to a new epoch.
    /// `last_input_sequence` is the newest input sent.
    fn drop_predictions(&mut self, last_input_sequence: u64) {
        self.begin_epoch(last_input_sequence);
        self.predicted_character_by_cell.clear();
        for unsettled_input in &mut self.unsettled_inputs {
            unsettled_input.epoch_number = self.epoch.epoch_number;
            unsettled_input.prediction = None;
        }
    }

    /// Begin the next epoch at the input `start_input_sequence`.
    fn begin_epoch(&mut self, start_input_sequence: u64) {
        self.epoch = PredictionEpoch {
            epoch_number: self.epoch.epoch_number + 1,
            start_input_sequence,
            can_prompt_confirm: self.is_prompt_open(),
        };
    }

    /// Add the sent input `input_sequence`, and predict it when every input
    /// before it has a place. An input that writes no bytes begins an epoch
    /// alone.
    fn record_input(&mut self, input_sequence: u64, input_effect: InputEffect, sent_at: Instant) {
        match input_effect {
            InputEffect::NoBytes => {
                self.begin_epoch(input_sequence);
                return;
            }
            InputEffect::Unknown { can_end_line } => {
                self.begin_epoch(input_sequence);
                if can_end_line {
                    self.line_end_input_sequence = input_sequence;
                    self.line_start_cell = None;
                }
            }
            InputEffect::Print(_)
            | InputEffect::Backspace
            | InputEffect::MoveLeft
            | InputEffect::MoveRight => {}
        }
        // A full list keeps the new input alone, with no place.
        let is_full = self.unsettled_inputs.len() == MAX_UNSETTLED_INPUT_COUNT;
        if is_full {
            self.unsettled_inputs.clear();
            self.predicted_character_by_cell.clear();
        }
        let prediction = if is_full {
            None
        } else {
            self.predict_input(input_effect, self.unsettled_inputs.back())
        };
        self.note_predicted_character(prediction);
        self.unsettled_inputs.push_back(UnsettledInput {
            input_sequence,
            input_effect: if is_full {
                InputEffect::Unknown {
                    can_end_line: false,
                }
            } else {
                input_effect
            },
            epoch_number: self.epoch.epoch_number,
            sent_at,
            prediction,
        });
    }

    /// Keep the character `prediction` shows in its cell.
    fn note_predicted_character(&mut self, prediction: Option<Prediction>) {
        if let Some(predicted_glyph) = prediction.and_then(|prediction| prediction.predicted_glyph)
        {
            self.predicted_character_by_cell
                .insert(predicted_glyph.cell, predicted_glyph.character);
        }
    }

    /// What an input with `input_effect` shows after `previous_input`, the
    /// unsettled input before it, or `None` when its place is not known. No
    /// input after the new one has a place. An input with no `previous_input`
    /// has a place only while every input the pane took is settled.
    fn predict_input(
        &self,
        input_effect: InputEffect,
        previous_input: Option<&UnsettledInput>,
    ) -> Option<Prediction> {
        let typed_pane_view = self.typed_pane_view.as_ref()?;
        if typed_pane_view.terminal_grid_view.view_row_offset != 0 {
            return None;
        }
        let start_cell = match previous_input {
            Some(previous_input) => previous_input.prediction?.cursor_cell,
            None if self.is_every_taken_input_settled() => typed_pane_view.find_cursor_cell()?,
            None => return None,
        };
        let find_character = |column: u16| {
            let cell = Point {
                column,
                row: start_cell.row,
            };
            self.predicted_character_by_cell
                .get(&cell)
                .copied()
                .or_else(|| typed_pane_view.find_shown_character(cell))
        };
        let next_column = start_cell.column.checked_add(1)?;
        let is_at_line_start = self.line_start_cell.is_some_and(|line_start_cell| {
            line_start_cell.row == start_cell.row && start_cell.column <= line_start_cell.column
        });
        let cursor_character = find_character(start_cell.column)?;
        let next_character = find_character(next_column);
        let is_last_column = next_column == typed_pane_view.terminal_grid_view.column_count;
        let is_before_blanks =
            cursor_character == ' ' && (is_last_column || next_character == Some(' '));
        let unchanged_prediction = Prediction {
            predicted_glyph: None,
            cursor_cell: start_cell,
        };
        match input_effect {
            InputEffect::Print(character) => {
                next_character?;
                if cursor_character != character && !is_before_blanks {
                    return None;
                }
                Some(Prediction {
                    predicted_glyph: Some(PredictedGlyph {
                        cell: start_cell,
                        character,
                        can_confirm_epoch: character != ' ' && cursor_character != character,
                    }),
                    cursor_cell: Point {
                        column: next_column,
                        row: start_cell.row,
                    },
                })
            }
            InputEffect::Backspace | InputEffect::MoveLeft if is_at_line_start => {
                Some(unchanged_prediction)
            }
            InputEffect::Backspace | InputEffect::MoveLeft => {
                let previous_cell = Point {
                    column: start_cell.column.checked_sub(1)?,
                    row: start_cell.row,
                };
                find_character(previous_cell.column)?;
                let is_backspace = input_effect == InputEffect::Backspace;
                if is_backspace && !is_before_blanks {
                    return None;
                }
                Some(Prediction {
                    predicted_glyph: is_backspace.then_some(PredictedGlyph {
                        cell: previous_cell,
                        character: ' ',
                        can_confirm_epoch: false,
                    }),
                    cursor_cell: previous_cell,
                })
            }
            InputEffect::MoveRight if is_before_blanks => Some(unchanged_prediction),
            InputEffect::MoveRight => {
                next_character?;
                Some(Prediction {
                    predicted_glyph: None,
                    cursor_cell: Point {
                        column: next_column,
                        row: start_cell.row,
                    },
                })
            }
            InputEffect::Unknown { .. } | InputEffect::NoBytes => None,
        }
    }

    /// Check every prediction against `typed_pane_view`, the pane's content in
    /// the newest complete frame, then drop the settled inputs, predict the
    /// others again when every taken input is settled, and read the frame's
    /// prompt. No epoch stays confirmed when the program changed the input line
    /// with no input. `last_input_sequence` is the newest input sent.
    fn take_typed_pane_view(
        &mut self,
        typed_pane_view: Option<TypedPaneView>,
        last_input_sequence: u64,
    ) {
        let has_new_geometry = match (&self.typed_pane_view, &typed_pane_view) {
            (Some(previous_view), Some(typed_pane_view)) => {
                previous_view.has_other_geometry(typed_pane_view)
            }
            (Some(_), None) => true,
            (None, _) => false,
        };
        self.typed_pane_view = typed_pane_view;
        if has_new_geometry {
            self.line_start_cell = None;
            self.settled_place = None;
        }
        match self.find_confirmed_epoch_number() {
            Some(_) if !has_new_geometry && self.has_program_changed_input_line() => {
                self.confirmed_epoch_number = 0;
            }
            Some(confirmed_epoch_number) if !has_new_geometry => {
                self.confirmed_epoch_number = confirmed_epoch_number;
            }
            _ => self.drop_predictions(last_input_sequence),
        }
        let mut last_settled_prediction = None;
        while self
            .unsettled_inputs
            .front()
            .is_some_and(|unsettled_input| {
                unsettled_input.input_sequence <= self.settled_input_sequence
            })
        {
            last_settled_prediction = self
                .unsettled_inputs
                .pop_front()
                .and_then(|settled_input| settled_input.prediction);
        }
        if self.is_every_taken_input_settled() {
            for unsettled_input in &mut self.unsettled_inputs {
                unsettled_input.prediction = None;
            }
            self.update_settled_place(last_settled_prediction);
        }
        self.predict_unplaced_inputs();
        self.read_prompt();
    }

    /// Whether the cursor moved, or the text before it in its row changed, while
    /// the pane took no input since the last settled place. `false` while the
    /// cursor is hidden.
    fn has_program_changed_input_line(&self) -> bool {
        let (Some(settled_place), Some(typed_pane_view)) =
            (&self.settled_place, &self.typed_pane_view)
        else {
            return false;
        };
        if settled_place.input_sequence != self.taken_input_sequence {
            return false;
        }
        let Some(cursor_cell) = typed_pane_view.find_cursor_cell() else {
            return false;
        };
        if cursor_cell != settled_place.cursor_cell {
            return true;
        }
        typed_pane_view
            .terminal_grid_view
            .row_snapshots
            .get(usize::from(cursor_cell.row))
            .is_some_and(|row_snapshot| {
                !has_same_text_before(
                    row_snapshot,
                    &settled_place.row_snapshot,
                    cursor_cell.column,
                )
            })
    }

    /// Note the place of the next key in a frame in which every taken input is
    /// settled. While the cursor is hidden, it is where
    /// `last_settled_prediction`, the newest input this frame settled, leaves
    /// the cursor. With neither, the last place stays.
    fn update_settled_place(&mut self, last_settled_prediction: Option<Prediction>) {
        let Some(typed_pane_view) = &self.typed_pane_view else {
            return;
        };
        let Some(cursor_cell) = typed_pane_view
            .find_cursor_cell()
            .or_else(|| last_settled_prediction.map(|prediction| prediction.cursor_cell))
        else {
            return;
        };
        if let Some(row_snapshot) = typed_pane_view
            .terminal_grid_view
            .row_snapshots
            .get(usize::from(cursor_cell.row))
        {
            self.settled_place = Some(SettledPlace {
                input_sequence: self.taken_input_sequence,
                cursor_cell,
                row_snapshot: Arc::clone(row_snapshot),
            });
        }
    }

    /// Whether the shell printed its prompt after it took the newest input that
    /// could end its input line.
    fn is_prompt_open(&self) -> bool {
        self.prompt_input_sequence
            .is_some_and(|prompt_input_sequence| {
                prompt_input_sequence >= self.line_end_input_sequence
            })
    }

    /// Whether the pane took no input that is not settled.
    fn is_every_taken_input_settled(&self) -> bool {
        self.taken_input_sequence == self.settled_input_sequence
    }

    /// The newest epoch that is confirmed once the frame is read, or `None` when
    /// the frame refutes a prediction. A frame confirms the epoch of each
    /// predicted character it shows with the cursor where that key or a later
    /// taken one leaves it. A frame that shows the effect of an input with no
    /// place confirms and refutes nothing.
    fn find_confirmed_epoch_number(&self) -> Option<u64> {
        let Some(typed_pane_view) = &self.typed_pane_view else {
            return Some(self.confirmed_epoch_number);
        };
        let taken_inputs: Vec<(&UnsettledInput, Prediction)> = {
            let mut taken_inputs = Vec::new();
            for unsettled_input in &self.unsettled_inputs {
                if unsettled_input.input_sequence > self.taken_input_sequence {
                    break;
                }
                let Some(prediction) = unsettled_input.prediction else {
                    return Some(self.confirmed_epoch_number);
                };
                taken_inputs.push((unsettled_input, prediction));
            }
            taken_inputs
        };
        let cursor_cell = typed_pane_view.find_cursor_cell();
        let is_settled = |unsettled_input: &UnsettledInput| {
            unsettled_input.input_sequence <= self.settled_input_sequence
        };
        // The newest taken input that leaves the cursor where the frame shows it.
        let cursor_input_index = cursor_cell.and_then(|cursor_cell| {
            taken_inputs
                .iter()
                .rposition(|(_, prediction)| prediction.cursor_cell == cursor_cell)
        });
        let mut confirmed_epoch_number = self.confirmed_epoch_number;
        let mut later_glyph_cells = HashSet::new();
        for (taken_index, (unsettled_input, prediction)) in taken_inputs.iter().enumerate().rev() {
            let Some(predicted_glyph) = prediction.predicted_glyph else {
                continue;
            };
            let is_replaced = !later_glyph_cells.insert(predicted_glyph.cell);
            if is_replaced {
                continue;
            }
            let is_shown = typed_pane_view.find_shown_character(predicted_glyph.cell)
                == Some(predicted_glyph.character);
            if !is_shown && is_settled(unsettled_input) {
                return None;
            }
            let is_cursor_after_glyph = cursor_input_index
                .is_some_and(|cursor_input_index| cursor_input_index >= taken_index);
            if is_shown && is_cursor_after_glyph && predicted_glyph.can_confirm_epoch {
                confirmed_epoch_number = confirmed_epoch_number.max(unsettled_input.epoch_number);
            }
        }
        let last_settled_index = taken_inputs
            .iter()
            .rposition(|(unsettled_input, _)| is_settled(unsettled_input));
        if let (Some(last_settled_index), Some(_)) = (last_settled_index, cursor_cell) {
            let is_cursor_predicted = cursor_input_index
                .is_some_and(|cursor_input_index| cursor_input_index >= last_settled_index);
            if !is_cursor_predicted {
                return None;
            }
        }
        Some(confirmed_epoch_number)
    }

    /// Predict the unsettled inputs that have no place, oldest first, up to the
    /// first one whose place stays unknown.
    fn predict_unplaced_inputs(&mut self) {
        self.predicted_character_by_cell.clear();
        for input_index in 0..self.unsettled_inputs.len() {
            if self.unsettled_inputs[input_index].prediction.is_none() {
                let previous_input = input_index
                    .checked_sub(1)
                    .map(|previous_index| &self.unsettled_inputs[previous_index]);
                let input_effect = self.unsettled_inputs[input_index].input_effect;
                let prediction = self.predict_input(input_effect, previous_input);
                if prediction.is_none() {
                    return;
                }
                self.unsettled_inputs[input_index].prediction = prediction;
            }
            self.note_predicted_character(self.unsettled_inputs[input_index].prediction);
        }
    }

    /// Read the prompt the frame names, and confirm the epoch when the prompt
    /// can. Then each input the pane took before that prompt, in an epoch not
    /// confirmed until then, becomes an input of unknown effect. It and every
    /// input after it lose their places. When the newest input that could end a
    /// line is the last one the pane took, and it is settled, the cursor is where
    /// the input line starts.
    fn read_prompt(&mut self) {
        if let Some(prompt_input_sequence) = self.unread_prompt_input_sequence.take() {
            self.prompt_input_sequence = Some(prompt_input_sequence);
            if self.epoch.can_prompt_confirm
                && prompt_input_sequence >= self.epoch.start_input_sequence
            {
                let mut has_unknown_place = false;
                for unsettled_input in &mut self.unsettled_inputs {
                    if unsettled_input.input_sequence <= prompt_input_sequence
                        && unsettled_input.epoch_number > self.confirmed_epoch_number
                    {
                        unsettled_input.input_effect = InputEffect::Unknown {
                            can_end_line: false,
                        };
                        has_unknown_place = true;
                    }
                    if has_unknown_place {
                        unsettled_input.prediction = None;
                    }
                }
                self.confirmed_epoch_number = self.epoch.epoch_number;
            }
        }
        if self.is_every_taken_input_settled()
            && self.prompt_input_sequence == Some(self.settled_input_sequence)
            && self.settled_input_sequence == self.line_end_input_sequence
        {
            self.line_start_cell = self
                .typed_pane_view
                .as_ref()
                .and_then(TypedPaneView::find_cursor_cell);
        }
    }

    /// The predictions the viewer draws, oldest first: each one up to the first
    /// input with no place or with an epoch that is not confirmed.
    fn list_drawn_predictions(&self) -> impl Iterator<Item = (&UnsettledInput, Prediction)> {
        self.unsettled_inputs
            .iter()
            .take_while(|unsettled_input| {
                unsettled_input.epoch_number <= self.confirmed_epoch_number
            })
            .map_while(|unsettled_input| Some((unsettled_input, unsettled_input.prediction?)))
    }
}

/// What a paint draws over the session's frame: the predicted cells of one row
/// of one pane, and its cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PredictedEcho {
    pane_id: PaneId,
    /// The predicted cells of the cursor's row.
    echo_cell_by_column: BTreeMap<u16, EchoCell>,
    /// Where the cursor is after the last drawn key.
    cursor_cell: Point,
}

/// One predicted cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EchoCell {
    character: char,
    is_underlined: bool,
}

impl PredictedEcho {
    /// `render_snapshot` with the predicted cells and the predicted cursor in
    /// their pane. A cell that shows the predicted character already stays as it
    /// is. Every other predicted cell keeps the colors of the cell it covers.
    /// `None` when the snapshot shows no content of that pane.
    pub(super) fn build_echoed_snapshot(
        &self,
        render_snapshot: &RenderSnapshot,
    ) -> Option<RenderSnapshot> {
        let pane_index = render_snapshot
            .pane_snapshots
            .iter()
            .position(|pane_snapshot| {
                pane_snapshot.pane_id == self.pane_id && pane_snapshot.terminal_grid_view.is_some()
            })?;
        let mut echoed_snapshot = render_snapshot.clone();
        let pane_snapshot = &mut echoed_snapshot.pane_snapshots[pane_index];
        pane_snapshot.cursor_snapshot.row_index = self.cursor_cell.row;
        pane_snapshot.cursor_snapshot.column_index = self.cursor_cell.column;
        let terminal_grid_view = pane_snapshot.terminal_grid_view.as_mut()?;
        let row_index = self.cursor_cell.row;
        let mut predicted_cells = Vec::new();
        for (&column_index, echo_cell) in &self.echo_cell_by_column {
            let Some(shown_cell) = terminal_grid_view.get_cell(row_index, column_index) else {
                continue;
            };
            if find_plain_character(shown_cell) == Some(echo_cell.character) {
                continue;
            }
            let mut cell_style = shown_cell.get_style();
            if echo_cell.is_underlined {
                cell_style.set_underline(UnderlineStyle::Single);
            }
            let predicted_cell = Cell::from_character(echo_cell.character, 1, cell_style);
            predicted_cells.push((column_index, predicted_cell));
        }
        if let Some(row_snapshot) = terminal_grid_view
            .row_snapshots
            .get_mut(usize::from(row_index))
        {
            *row_snapshot = Arc::new(row_snapshot.rebuild_with_cells(&predicted_cells));
        }
        Some(echoed_snapshot)
    }
}

#[cfg(test)]
impl PredictedEcho {
    /// `predicted_text`, ASCII text typed from `first_cell` of `pane_id`.
    pub(super) fn build_for_test(pane_id: PaneId, first_cell: Point, predicted_text: &str) -> Self {
        let echo_cell_by_column: BTreeMap<u16, EchoCell> = (first_cell.column..)
            .zip(predicted_text.chars())
            .map(|(column_index, character)| {
                let echo_cell = EchoCell {
                    character,
                    is_underlined: false,
                };
                (column_index, echo_cell)
            })
            .collect();
        PredictedEcho {
            pane_id,
            echo_cell_by_column,
            cursor_cell: first_cell,
        }
    }
}

#[cfg(test)]
mod tests;
