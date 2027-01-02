//! The viewer half of koshi: one attached terminal's own side of a session.
//!
//! A session is authoritative over tabs, panes, and the processes inside them.
//! A viewer owns the terminal in front of the user: its size, the settings it
//! reads from its own config, the colors it paints koshi's chrome with, and the
//! keymap it resolves its own keys against. It also decides what every key and
//! mouse event over its frame means. The two talk only through the session's
//! command door and its event feed.
//!
//! Colors live with the viewer: the frame a session hands out says *which pane
//! is focused*, and each viewer looks up what "focused" looks like in its own
//! theme. Two viewers of one session can paint it two different ways at once.

/// The bare `koshi` launch.
pub mod app;

/// The attached client: join a running session over its control socket and
/// read its event stream. A switch re-attaches the same terminal to the named
/// session; a broken link to a session on a server dials that server again
/// until the user quits while `remote-reconnect` is on; a detach, the session
/// ending, and a broken link to a session on this machine end the client.
pub mod attach;

mod console_colors;
mod console_glyphs;
mod floating_pane_tray;

pub mod input;

mod keybinding_hint_popup;

mod motion;
pub mod mouse;

mod notification_center;
mod notification_history;
mod notification_toast;
mod paste_classifier;
mod prompt_card;

/// The list of the sessions of this machine and of every saved server.
pub mod session_list;
mod session_list_popup;

mod viewer_opener;

/// The outer terminal an attached client owns: its viewer, its input thread,
/// and painting frames into it.
pub(crate) mod terminal;

pub use terminal::{probe_terminal_pictures, TerminalPictures};

pub mod theme;

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use koshi_config::conflict::{
    build_keymap_layers, detect_conflicts, ConflictReport, KeymapLayer, KeymapVerdict,
};
use koshi_config::hints::KeymapHintCatalog;
use koshi_config::layer::{
    ConfigFileReading, ConfigLayers, PartialKeybindingsConfig, ViewerConfigReading,
};
use koshi_config::types::{ClientConfig, RemoteServerConfig};
use koshi_core::action::ActionReference;
use koshi_core::command::{Command, TiledPlacementTarget};
use koshi_core::event::{HeldCommandRejection, RejectReason};
use koshi_core::geometry::Direction;
use koshi_core::key::PendingKeySequence;
use koshi_core::lock::LockMode;
use koshi_core::notification::end_sentence;
use koshi_core::notification::NotificationId;
use koshi_core::notification::{NotificationSeverity, MAX_QUEUED_NOTIFICATION_COUNT};
use koshi_core::registry::ActionRegistry;
use koshi_core::{
    geometry::{PaneArea, Point, Size},
    ids::{ClientId, CommandId, FloatingPaneId, PaneId, SessionId, TabId},
};
use koshi_ipc::placement::PanePlacementPreviewTarget;
use koshi_ipc::protocol::PaintedInputView;
use koshi_ipc::transfer::TransferId;
use koshi_layout::placement::PlacedTabLayout;
use koshi_observability::cleanup::TerminalCleanupGuard;
use koshi_renderer::border_glyphs::BorderGlyphSet;
use koshi_renderer::notification::{
    NotificationCardRow, NotificationCenterLayout, NotificationToastLayout, WaitingEditChoice,
};
use koshi_renderer::placement::{PlacedPreview, PlacementPreviewError};
use koshi_renderer::prompt_card::PromptCardButton;
use koshi_renderer::region::solve_core_regions;
use koshi_renderer::snapshot::{
    ClientSnapshot, FloatingPaneTray, LinkStatus, LinkedTag, PlacementHandleHover,
    PlacementPreview, PlacementSnapshot, RenderSnapshot, SessionSnapshot,
};
use koshi_renderer::theme::{ColorDepth, Theme};
use koshi_renderer::{ChromeButton, TooltipHover};

use crate::input::InputReadClock;
use crate::keybinding_hint_popup::KeybindingHintPopupState;
use crate::mouse::{LastPress, LeftButtonGesture, MouseCapture, SentFloatingPaneMove, TablinePeek};
use crate::notification_history::{
    NotificationCenterState, NotificationHistory, NotificationTakeError,
};
use crate::prompt_card::PromptCardState;
use crate::session_list_popup::{PickedSessionListRow, SessionListChoice, SessionListPopup};

#[cfg(test)]
mod tests;

/// Compute the pane area left by the compiled-in navigator and hint regions.
///
/// An `80x24` viewport reports `Reported(80x22)`. A viewport shorter than the
/// two rows reports zero rows instead of an invalid negative size.
#[must_use]
pub(crate) fn compute_core_pane_area(viewport_size: Size) -> PaneArea {
    PaneArea::Reported(solve_core_regions(viewport_size).pane_rect.size)
}

/// How long the pointer must remain over a placement tab before it is previewed.
pub(crate) const PLACEMENT_TAB_HOVER_DELAY_DURATION: Duration = Duration::from_millis(200);

/// The most `Copy` command numbers a viewer keeps while their copies have not
/// arrived: 16. A seventeenth takes the place of the oldest.
pub(crate) const MAX_SENT_COPY_REQUEST_COUNT: usize = 16;

/// How long the tabline draws `RECONNECTED` after a redial joins the
/// session again: 2 seconds.
pub(crate) const RECONNECTED_TAG_DURATION: Duration = Duration::from_secs(2);

/// The warning a viewer posts to its own notification queue for each key or
/// paste request the session dropped: each one typed against a frame older
/// than the last move of the viewer's input pane by others.
pub(crate) const DROPPED_INPUT_NOTIFICATION_TEXT: &str =
    "Keys not sent: your view changed as you typed. Type them again.";

/// The viewer-owned state for one placement interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlacementMode {
    /// The pane being placed. A left press on another pane in placement mode
    /// selects that pane instead.
    pub(crate) source_pane_id: PaneId,
    /// The tab whose layout holds the source pane, or `None` while the source
    /// pane floats. A painted frame that focuses a tiled source pane sets it to
    /// that frame's active tab, and each accepted preview sets it to the tab
    /// that preview names, or to `None` for a floating source: after
    /// `pane-123` moves from tab `#1` to tab `#2`, both set `#2`.
    pub(crate) source_tab_id: Option<TabId>,
    /// The tab currently being previewed.
    pub(crate) destination_tab_id: TabId,
    /// The edge used by the last insertion selection.
    pub(crate) placement_direction: Direction,
    /// The checked target selected from the held placement preview.
    pub(crate) placement_target: Option<TiledPlacementTarget>,
    /// The id of the placement Enter or a mouse drop confirmed for
    /// `placement_target`, until the session rejects it or a frame names it as
    /// the client's last applied placement. `None` before a confirmation.
    pub(crate) pending_placement_command_id: Option<CommandId>,
}

/// One viewer-owned mouse drag that may confirm a placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacementDrag {
    /// The screen position where the drag began.
    pub(crate) start_position: Point,
    /// Whether the pointer has reached a different position during this drag.
    pub(crate) has_pointer_moved: bool,
    /// Shift+drag selects insertion targets; a plain drag selects swaps.
    pub(crate) is_insertion_drag: bool,
}

/// A placement tab hover waiting to select its tab as the destination once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacementTabHover {
    /// The tab under the pointer.
    pub(crate) tab_id: TabId,
    /// When the pointer entered the tab.
    pub(crate) entered_at: Instant,
    /// Whether the hover already selected its tab as the destination.
    pub(crate) is_destination_tab_selected: bool,
}

/// How long the current placement mode lasts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PlacementModeLifetime {
    /// Until Esc. `core:begin-pane-placement` (`<C-p> m` by default) opens
    /// this lifetime. With `stay-in-pane-placement-mode-after-placement`
    /// `#false`, an accepted placement also ends it.
    #[default]
    UntilCancelled,
    /// Until the pane-handle drag that opened it ends. After a release that
    /// confirmed a placement, it lasts until a frame shows that placement,
    /// the session rejects it, or the first frame after a resync arrives,
    /// whatever `stay-in-pane-placement-mode-after-placement` says.
    UntilDragEnds,
}

/// One viewer's pane placement mode and the placement preview it holds. A
/// clone shares the held preview.
#[derive(Debug, Clone, Default)]
pub(crate) struct PlacementState {
    /// The preview of placement mode's source pane and destination tab, from
    /// the newest applied frame whose preview names that pane and tab. `None`
    /// with no placement mode, and while no frame carried that preview yet.
    placement_preview: Option<Arc<PlacementPreview>>,
    /// The local placement interaction, if the viewer is choosing a destination.
    placement_mode: Option<PlacementMode>,
    /// How long the current placement interaction lasts.
    placement_mode_lifetime: PlacementModeLifetime,
    /// Whether [`Client::set_frame_view`] reconciles a submitted placement. It
    /// is set when a frame shows this viewer's applied placement, and when a
    /// resync, restart, or redial lost the session's answer. The reconciling
    /// view clears the placement draft, and its tab or focus change does not
    /// cancel pane placement mode.
    needs_placement_reconciliation: bool,
    /// The mouse drag that placement mode currently owns.
    placement_drag: Option<PlacementDrag>,
    /// The tab hover waiting to select its tab as the destination.
    placement_tab_hover: Option<PlacementTabHover>,
    /// The session's answer to placement mode's selected target in the held
    /// available preview, as [`Client::update_placement_target_outcome`] last
    /// built it.
    placement_target_outcome: Option<PlacementTargetOutcome>,
}

/// The session's answer to placement mode's selected target in one available
/// placement preview, built once for that preview and target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlacementTargetOutcome {
    /// The available preview the answer is built from.
    pub(crate) placement_preview: Arc<PlacementPreview>,
    /// The selected target.
    pub(crate) placement_target: TiledPlacementTarget,
    /// The preview's displayed tab with the target placed, and the layout a
    /// placement command carries for it, or the session's refusal of the
    /// target ([`PlacementSnapshot::build_placed_preview`]).
    pub(crate) placed_preview: Result<PlacedPreview, PlacementPreviewError>,
}

/// The viewer-local mode that moves a pane without pane placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneMoveMode {
    /// The move chooser, which the `pane-move-choice` keymap mode resolves
    /// keys in and the tabline tags `MOVE`. `core:begin-pane-placement`
    /// (`<C-p> m` by default) opens it while this viewer draws an unpinned
    /// floating pane.
    Choice,
    /// Floating pane move mode, which the `floating-pane-move` keymap mode
    /// resolves keys in and the tabline tags `MOVE FLOAT`. It owns the mouse.
    FloatingPaneMove(FloatingPaneMoveSelection),
}

/// The floating pane that floating pane move mode moves, the cell its arrow
/// keys moved it to, and whether the mode waits for the move it sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FloatingPaneMoveSelection {
    /// The floating pane that the arrow keys, Enter, and a mouse drag move.
    pub(crate) selected_floating_pane_id: FloatingPaneId,
    /// The top-left cell the arrow keys moved the selected pane to, counted
    /// from the pane-area origin, which this viewer draws until Enter sends
    /// it. `None` before an arrow key moves the pane, after Enter, and after a
    /// painted frame that does not draw the pane or draws it pinned.
    pub(crate) draft_top_left_cell: Option<Point>,
    /// The command id of the floating pane move that the mode sent from Enter
    /// or a mouse release, while the mode waits for the session's answer.
    /// `None` while the mode waits for no move. The wait ends when the session
    /// rejects the move, or at the first frame applied with no sent move drawn
    /// ahead of the session: the move ran when that frame names it. While it
    /// is set, the mode stays on, keys that move, select, open, or close
    /// change nothing, and a left press selects and drags nothing. This holds
    /// also after a resync or a new link drops the sent move that this viewer
    /// draws ahead of the session.
    pub(crate) pending_move_command_id: Option<CommandId>,
}

/// The viewer fields [`Client::apply_render_snapshot`] and
/// [`Client::update_pointer_hover_for_frame`] change, copied before one frame
/// is applied. [`Client::restore_viewer`] puts them back.
pub(crate) struct ViewerRestorePoint {
    /// The base input mode.
    lock_mode: LockMode,
    /// The lock command whose lock mode the viewer shows before the session
    /// runs it.
    pending_lock_command_id: Option<CommandId>,
    /// Whether mouse-select is on.
    is_mouse_selection_enabled: bool,
    /// The multi-chord binding being typed.
    pending_key_sequence: Option<PendingKeySequence>,
    /// Where the tab strip is scrolled.
    tabline_peek: Option<TablinePeek>,
    /// The active tab of the newest painted frame.
    active_tab_id: Option<TabId>,
    /// The focused pane of the newest painted frame.
    focused_pane_id: Option<PaneId>,
    /// The focused pane in the active tab of the newest painted frame.
    active_tab_focused_pane_id: Option<PaneId>,
    /// The tab ids of the newest painted frame.
    visible_tab_ids: Vec<TabId>,
    /// Pane placement mode and its held preview.
    placement_state: PlacementState,
    /// The move chooser or floating pane move mode.
    pane_move_mode: Option<PaneMoveMode>,
    /// The floating pane move a grab-handle release sent, which this viewer
    /// draws ahead of the session.
    sent_floating_pane_move: Option<SentFloatingPaneMove>,
    /// The open floating pane tray.
    floating_pane_tray: Option<FloatingPaneTray>,
    /// The notification center as it stood: open or sliding out, its scroll,
    /// its selected card and its slide. `None` while it was closed.
    notification_center_state: Option<NotificationCenterState>,
    /// What the pointer was over.
    pointer_hover: PointerHover,
}

/// The rows of one card that were on the screen, from its top border down,
/// in one or more frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadCardRows {
    /// The card's entry.
    notification_id: NotificationId,
    /// The width of the center's body the rows were counted in.
    body_column_count: u16,
    /// How many rows were on the screen, counted from the top border.
    row_count: usize,
    /// Whether the card's bottom border is one of them.
    is_whole: bool,
}

/// Where a painted frame drew the notification center: its layout, and the
/// card each body row drew ([`DrawnNotifications::center_card_rows`](koshi_renderer::snapshot::DrawnNotifications::center_card_rows)).
type CenterPlacement = (NotificationCenterLayout, Arc<[Option<NotificationCardRow>]>);

/// What the painted frames drew, and when they began to draw it: the newest
/// painted frame and each frame painted since `drawn_since` drew
/// `drawn_placement`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SteadyPlacement<Placement> {
    /// What the frames drew.
    drawn_placement: Placement,
    /// When the first of those frames was painted.
    drawn_since: Instant,
}

/// What the terminal shows of the notification center, as the last frame
/// written to it draws it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaintedNotificationCenter {
    /// It shows no center, and no key is held back.
    Absent,
    /// It shows the center.
    Drawn,
    /// It shows a center that closed when its last question ended. Every key
    /// is held back.
    DrawnAfterItsQuestionsEnded,
    /// It stopped showing such a center at this instant. A key read at or
    /// before it is held back.
    GoneSince(Instant),
}

/// What a viewer's pointer is over at its pointer cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PointerHover {
    /// The pane the pointer is over, or `None` when it is over chrome or off
    /// every pane. The renderer draws an unfocused hovered pane in the hover
    /// color.
    hovered_pane_id: Option<PaneId>,
    /// The client chip, `+N` mark or chrome button the pointer is over, or
    /// `None` over none of them, while
    /// `Client::is_tooltip_closed_until_mouse_event` holds, and over the
    /// button `Client::pressed_chrome_button` names. The renderer opens the
    /// tooltip at it.
    tooltip_hover: Option<TooltipHover>,
    /// Where the pointer rests on a pane's placement handle or on the tiled
    /// top border that shows it, or `None` off both.
    placement_handle_hover: Option<PlacementHandleHover>,
    /// The prompt card button the pointer is over, or `None` off every
    /// card button. The renderer draws it in the hover style.
    hovered_prompt_card_button: Option<PromptCardButton>,
}

/// What a viewer-local action, or a mouse event that pane placement owns, asks
/// of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlacementInputAction {
    /// Focus the pane a mouse pickup selected as the placement source pane.
    FocusPane {
        /// The pane the pickup selected.
        pane_id: PaneId,
    },
    /// Send `command` under `command_id`, issued by this viewer's key
    /// binding: the `MoveFloatingPane` that floating pane move mode recorded
    /// as sent, the `FocusPane` that focuses the floating pane that floating
    /// pane move mode selected, the command of the floating pane tray's
    /// selected tile (a `ToggleFloatingPaneMinimized`, or the `NewPane` of the
    /// `+ new` tile), or the `FocusPane` of the selected notification card.
    SubmitCommand {
        /// The id the command carries.
        command_id: CommandId,
        /// The command to send.
        command: Command,
    },
    /// Confirm the tiled placement that placement mode recorded as pending
    /// under `command_id` (`ConfirmPanePlacement`).
    ConfirmPlacement {
        /// The id the confirmation carries.
        command_id: CommandId,
        /// The pane being placed.
        source_pane_id: PaneId,
        /// Where the pane goes.
        placement_target: TiledPlacementTarget,
        /// The destination tab as this viewer draws it after the placement
        /// ([`PlacementSnapshot::build_placed_preview`]).
        expected_placed_tab_layout: Box<PlacedTabLayout>,
    },
    /// Run `file_upload_action` on the paste upload the attachment holds.
    FileUpload {
        /// The file upload action a key, a card button or `koshi actions run`
        /// asked for.
        file_upload_action: FileUploadAction,
    },
    /// Answer the question before an Enter after lost input: send the input
    /// that waits, or drop it.
    AnswerSendEnterQuestion {
        /// Whether the input that waits goes to the pane.
        should_send: bool,
    },
    /// Consume the event without a request or command.
    Consumed,
}

/// One action on the paste upload the attachment holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileUploadAction {
    /// `core:upload-pasted-files`: the question card's files upload.
    UploadPastedFiles,
    /// `core:paste-pasted-text`: the question card's paste goes up exactly as
    /// pasted.
    PastePastedText,
    /// `core:stop-file-upload`: the upload stops, nothing is pasted, and the
    /// held input is dropped.
    StopFileUpload,
    /// `core:upload-clipboard-image`: the clipboard image of this machine
    /// uploads, and its path is pasted.
    UploadClipboardImage,
}

/// How this viewer answers a download offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadAnswer {
    /// Save the offer's files to this machine's download folder.
    Save,
    /// Deny the offer.
    Deny,
}

/// How this viewer answers an open request's question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewerOpenAnswer {
    /// Open the request's targets once.
    Open,
    /// Open the request's targets, and add their URL scheme to
    /// `open-url-schemes`.
    AlwaysOpen,
    /// Refuse the request.
    Deny,
}

/// How this viewer answers a clipboard read request's question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardReadAnswer {
    /// Read the clipboard for this request.
    AllowOnce,
    /// Refuse the request.
    Deny,
}

/// How this viewer answers a viewer socket request's question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewerSocketAnswer {
    /// Relay the socket for this request.
    AllowOnce,
    /// Relay the socket, and share it for every request to this server.
    AlwaysShareSocket,
    /// Refuse the request.
    DenyShareSocket,
}

/// How this viewer answers the question about a forward that a pane asks it to
/// carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForwardStartAnswer {
    /// Carry this forward.
    AllowOnce,
    /// Carry this forward, and every later one to the same target of this
    /// server.
    AlwaysAllowTarget,
    /// Refuse the forward.
    Deny,
}

/// One attached terminal's view side: its id, its own terminal size, its event
/// feed from the session, the settings it read from its own config, the chrome
/// colors and keymap resolved from them, and the outer-terminal restore guard.
///
/// The binary's event loop drives it; it can never mutate session or pane
/// data.
pub struct Client {
    /// This client's identifier, the one its input events and commands carry.
    client_id: ClientId,
    /// The session that supplied the current event stream.
    session_id: Option<SessionId>,
    /// The client's own outer-terminal size in cells. Updated from resize
    /// events and reported to the session, which reconciles tab sizes from
    /// every viewer's report; this copy is the client's alone.
    viewport_size: Size,
    /// This viewer's stored config overrides, one layer per config file, as
    /// [`apply_config_reading`](Self::apply_config_reading) last left them. A
    /// refused file keeps the layer it had before.
    config_layers: ConfigLayers,
    /// The count of changes to [`config_layers`](Self::config_layers), which a
    /// frame compares to repaint the colors, the hint bar and the keybinding
    /// hint popup after a change.
    config_revision: u64,
    /// The `keybinding.kdl` layer whose conflict check failed last, or `None`.
    /// A reading that parses into this same layer runs no check again. A
    /// reading that parses into the running layer clears it.
    refused_keybindings_config_layer: Option<PartialKeybindingsConfig>,
    /// The settings this viewer owns, folded from [`config_layers`](Self::config_layers).
    client_config: ClientConfig,
    /// The chrome colors [`client_config`](Self::client_config)'s theme
    /// resolves to, held resolved: a frame reads them by borrow.
    theme: Theme,
    /// The keymap this viewer resolves its own keys against, built from
    /// [`client_config`](Self::client_config)'s keybindings and the action
    /// table.
    keymap_catalog: KeymapHintCatalog,
    /// The action table a bound name is checked against — for the hint bar's
    /// labels and the `is_continuous` flag a repeat-capable binding re-arms on.
    /// Dispatch itself happens on the session, against its own table.
    registry: ActionRegistry,
    /// This viewer's base input mode. It decides what a key means when no local
    /// submode owns the keyboard. Pane placement mode, the move chooser,
    /// floating pane move mode, and the floating pane tray overlay this value
    /// without changing it: each returns to Normal or Locked.
    /// The session keeps its own copy, which `koshi lock --client` reaches and
    /// `koshi inspect client` reports.
    lock_mode: LockMode,
    /// The newest lock command this viewer sent, or holds to send, whose lock
    /// mode [`lock_mode`](Self::lock_mode) shows before the session runs it.
    /// While it is set, a painted frame that does not name it as the last
    /// settled lock command leaves `lock_mode` as it is. `None` when no lock
    /// command waits.
    pending_lock_command_id: Option<CommandId>,
    /// Whether this viewer grabs the mouse for text selection. It decides what
    /// a press means before anything is sent. The session keeps its own copy,
    /// which the frame carries for the mode indicator and the hint bar's label.
    is_mouse_selection_enabled: bool,
    /// The input fields of the newest frame this viewer wrote to its terminal,
    /// on any connection of this attachment, which the screen shows until the
    /// next frame is written. `None` before the first frame.
    painted_input_view: Option<PaintedInputView>,
    /// The multi-chord binding being typed, if any. Held chords belong to
    /// koshi and never reach a pane.
    pending_key_sequence: Option<PendingKeySequence>,
    /// What the terminal shows of the notification center, which decides the
    /// keys held back ([`Client::is_key_for_closed_center`]).
    painted_notification_center: PaintedNotificationCenter,
    /// How far the selected card of the center was on the screen.
    read_card_rows: Option<ReadCardRows>,
    /// The number and the layout of the toast the painted frames drew, or
    /// `None` while the newest painted frame drew no toast.
    steady_toast_placement: Option<SteadyPlacement<(u64, NotificationToastLayout)>>,
    /// The layout and the card rows of the notification center the painted
    /// frames drew, or `None` while the newest painted frame drew no center.
    steady_center_placement: Option<SteadyPlacement<CenterPlacement>>,
    /// The read times of this terminal's input events, shared with its input
    /// thread: no input timer is judged at the clock while an event the thread
    /// read is still on its way.
    input_read_clock: Arc<InputReadClock>,
    /// The most recent mouse press, compared with the next press to tell a
    /// double click from two separate clicks. `None` before this viewer has
    /// pressed anything.
    last_mouse_press: Option<LastPress>,
    /// The pane a forwarded press captured, the button that pressed it, and
    /// the cell its last forwarded report named. While a button is held, its
    /// drags and its release go to this pane even as the pointer leaves it,
    /// and a drag or release with no capture is not forwarded. Set when this
    /// viewer forwards a press, and cleared by the next release, which is
    /// forwarded whatever the frame says the pane's program reports. The events
    /// that `unreleased_mouse_capture` lists end it before that. A new link to
    /// the session drops it with no release owed
    /// ([`end_mouse_gestures`](Client::end_mouse_gestures)).
    ///
    /// A press always names its button; some terminals report every drag and
    /// release as the left button. Drags and the release read the stored
    /// button.
    mouse_capture: Option<MouseCapture>,
    /// A capture this viewer ended before its button's release reached the
    /// pane's program: a press of the same button, a forwarded press of
    /// another button, placement mode opening, or a painted frame that no
    /// longer draws the pane ended it. The program is owed one release of
    /// that button at the capture's last cell
    /// ([`take_mouse_capture_release`](Client::take_mouse_capture_release)).
    /// A new link to the session drops it.
    unreleased_mouse_capture: Option<MouseCapture>,
    /// The one koshi gesture the held left button drives. The left press that
    /// begins it sets it. Its release, the next left press, and every event
    /// that ends held gestures clear it.
    left_button_gesture: Option<LeftButtonGesture>,
    /// The numbers of the `Copy` commands this viewer sent whose copy has not
    /// arrived, oldest first, at most [`MAX_SENT_COPY_REQUEST_COUNT`]. A copy
    /// that names one of them is the person's own copy.
    sent_copy_request_ids: VecDeque<u64>,
    /// The number the next `Copy` command of this viewer takes.
    next_copy_request_id: u64,
    /// The floating pane move a grab-handle release sent, drawn ahead of the
    /// session until an applied frame names it, the session rejects it, or
    /// the session drops events.
    sent_floating_pane_move: Option<SentFloatingPaneMove>,
    /// Where this viewer's tab strip is scrolled, and the tab it was scrolled
    /// on. `None` follows the active tab. A [`TablinePeek`] records the active
    /// tab and the first visible tab index. The peek belongs to the tab it was
    /// made on, and [`Client::note_active_tab`] throws it away as soon as the
    /// viewer sees a frame on another tab.
    tabline_peek: Option<TablinePeek>,
    /// The server that runs the session, as the tabline names it: `desk`.
    /// `None` for a session on this machine.
    server_label: Option<Arc<str>>,
    /// The line the pane's view showed on its top row when the last edge-scroll
    /// step was asked for, awaiting the session's report of where the view
    /// landed. Set only for a scroll the selection drag's timer asked for.
    selection_scroll_origin_row_index: Option<u64>,
    /// The cell of the last mouse event this viewer read, or `None` before
    /// the first one. The hovered pane and the placement handle hover are
    /// found at this cell ([`Client::update_pointer_hover`],
    /// [`Client::update_pointer_hover_for_frame`]).
    pointer_position: Option<Point>,
    /// What this viewer's pointer is over at `pointer_position`.
    pointer_hover: PointerHover,
    /// Whether a key press or a focus loss closed the tooltip. The next mouse
    /// event clears it.
    is_tooltip_closed_until_mouse_event: bool,
    /// The chrome button whose tooltip a press on it closed, or `None`. It
    /// stays set while the pointer hovers that button, wherever the frame
    /// draws it, and clears once the pointer hovers anything else: `[?]`
    /// pressed opens the popup with no tooltip, a motion along `[?]` or a
    /// resize that moves `[?]` under the pointer keeps the tooltip closed,
    /// and a motion off it clears the field.
    pressed_chrome_button: Option<ChromeButton>,
    /// Whether this viewer holds a link to its session, and how it is getting
    /// one back when it does not. The tabline draws
    /// `RECONNECTING (attempt 4, retry in 8s)` while it holds
    /// `LinkStatus::Redialing(Reconnecting { attempt: 4, retry_in_seconds: Some(8) })`.
    link_status: LinkStatus,
    /// When the tabline stops drawing `RECONNECTED`, or `None` while it
    /// does not draw it. A redial that joins the session again sets it to
    /// [`RECONNECTED_TAG_DURATION`] after the join.
    reconnected_tag_hidden_at: Option<Instant>,
    /// How many whole seconds the session gives no answer, as the tabline draws
    /// it in `no answer for 5s`, or `None` while it draws no such tag.
    no_answer_seconds: Option<u32>,
    /// This viewer's pane placement mode and the placement preview it holds.
    placement_state: PlacementState,
    /// The active tab in the newest painted frame.
    active_tab_id: Option<TabId>,
    /// The focused pane in the newest painted frame.
    focused_pane_id: Option<PaneId>,
    /// The focused pane in the active tab of the newest painted frame, also
    /// while a floating pane takes this viewer's input. Pane placement mode
    /// that a key opens places this pane.
    active_tab_focused_pane_id: Option<PaneId>,
    /// The tab ids in display order in the newest painted frame.
    visible_tab_ids: Vec<TabId>,
    /// The move chooser or floating pane move mode, or `None` when neither is
    /// on. It is `None` while pane placement mode is on.
    pane_move_mode: Option<PaneMoveMode>,
    /// The floating pane tray this viewer shows under its tabline button, or
    /// `None` while the tray is closed. It is `None` while any other local
    /// submode is on, and while the viewer is not [`LinkStatus::Linked`].
    floating_pane_tray: Option<FloatingPaneTray>,
    /// The keybinding hint popup this viewer shows over every other surface,
    /// or `None` while it is closed. It stays open over every other mode, and
    /// while the viewer is not [`LinkStatus::Linked`].
    keybinding_hint_popup: Option<KeybindingHintPopupState>,
    /// The open session list, or `None` while it is closed.
    session_list: Option<SessionListPopup>,
    /// The row picked in the session list that the attachment has not taken.
    session_list_choice: Option<SessionListChoice>,
    /// What the list showed of that row.
    picked_session_list_row: Option<PickedSessionListRow>,
    /// Whether `koshi actions run` may open and work the screens that show this
    /// terminal's own rows and cards, the session list and the notification
    /// center: the session runs on this machine, and this viewer reaches what
    /// its account reaches.
    is_viewer_screen_requestable: bool,
    /// The prompt card this viewer shows at the bottom of its pane area,
    /// or `None` while it shows none. The attachment sets it while a paste
    /// upload asks or runs. It stays while the link to the session drops.
    prompt_card: Option<PromptCardState>,
    /// This viewer's own notification queue, and every entry it took from its
    /// session's queue, merged in one bounded history.
    notification_history: NotificationHistory,
    /// The answers this viewer's keys and clicks gave to download offers
    /// since the attachment last took them, oldest first
    /// ([`take_download_answers`](Self::take_download_answers)).
    queued_download_answers: Vec<(TransferId, DownloadAnswer)>,
    /// The answers to open request questions queued since the attach loop
    /// last took them, oldest first: the request number and the answer.
    queued_viewer_open_answers: Vec<(u64, ViewerOpenAnswer)>,
    /// The answers to viewer socket questions queued since the attach loop
    /// last took them, oldest first: the request number and the answer.
    queued_viewer_socket_answers: Vec<(u64, ViewerSocketAnswer)>,
    queued_clipboard_read_answers: Vec<(u64, ClipboardReadAnswer)>,
    /// The answers to forward questions queued since the attach loop last took
    /// them, oldest first: the request number and the answer.
    queued_forward_start_answers: Vec<(u64, ForwardStartAnswer)>,
    /// The answers to waiting edits of the session folder queued since the
    /// attach loop last took them, oldest first: the entry number of the edit
    /// and the choice.
    queued_waiting_edit_answers: Vec<(u64, WaitingEditChoice)>,
    /// The answer to the question about every saved file that waits, given
    /// since the last take: `Some(true)` for `Send all`.
    queued_waiting_summary_answer: Option<bool>,
    /// The answer to the question whether the server of this attachment may
    /// act on this machine, given since the attach loop last took it.
    answered_can_server_act_on_viewer: Option<bool>,
    /// The answer to the question whether this terminal moves to a saved
    /// server, until the attach loop takes it: `true` for `Allow`.
    answered_move_request: Option<bool>,
    /// The keyboard focus the outer terminal last reported: `Some(true)` after
    /// `CSI I`, `Some(false)` after `CSI O`, and `None` before its first
    /// report.
    reported_is_terminal_focused: Option<bool>,
    /// Whether this viewer's standard output is a terminal. A viewer whose
    /// output is a pipe or a file writes no attention bell. `false` until
    /// [`set_output_terminal`](Self::set_output_terminal) sets it.
    is_output_terminal: bool,
    /// Restores the outer terminal when the client ends or the process
    /// panics. Held to be dropped with the client; nothing reads it.
    _terminal_cleanup_guard: TerminalCleanupGuard,
}

impl Client {
    /// Build a client from its id, its terminal's current size, and the
    /// outer-terminal cleanup guard.
    ///
    /// It starts on the built-in defaults: no stored config layers, the stock
    /// palette, and the shipped keymap. The files the user wrote arrive
    /// through [`apply_config_reading`](Self::apply_config_reading).
    #[must_use]
    pub fn from_client_id_and_viewport_size(
        client_id: ClientId,
        viewport_size: Size,
        terminal_cleanup_guard: TerminalCleanupGuard,
    ) -> Self {
        let config_layers = ConfigLayers::default();
        let client_config = config_layers.resolve_effective_client_config();
        let theme = theme::resolve_theme(&client_config.theme);
        let registry = ActionRegistry::new();
        let keymap_catalog = KeymapHintCatalog::from_registry(&registry);
        Client {
            client_id,
            session_id: None,
            viewport_size,
            config_layers,
            config_revision: 0,
            refused_keybindings_config_layer: None,
            client_config,
            theme,
            keymap_catalog,
            registry,
            lock_mode: LockMode::Normal,
            pending_lock_command_id: None,
            is_mouse_selection_enabled: false,
            painted_input_view: None,
            pending_key_sequence: None,
            painted_notification_center: PaintedNotificationCenter::Absent,
            read_card_rows: None,
            steady_toast_placement: None,
            steady_center_placement: None,
            input_read_clock: Arc::default(),
            last_mouse_press: None,
            mouse_capture: None,
            unreleased_mouse_capture: None,
            left_button_gesture: None,
            sent_copy_request_ids: VecDeque::new(),
            next_copy_request_id: 0,
            sent_floating_pane_move: None,
            tabline_peek: None,
            server_label: None,
            selection_scroll_origin_row_index: None,
            pointer_position: None,
            pointer_hover: PointerHover::default(),
            is_tooltip_closed_until_mouse_event: false,
            pressed_chrome_button: None,
            link_status: LinkStatus::Linked,
            reconnected_tag_hidden_at: None,
            no_answer_seconds: None,
            placement_state: PlacementState::default(),
            active_tab_id: None,
            focused_pane_id: None,
            active_tab_focused_pane_id: None,
            visible_tab_ids: Vec::new(),
            pane_move_mode: None,
            floating_pane_tray: None,
            keybinding_hint_popup: None,
            session_list: None,
            session_list_choice: None,
            picked_session_list_row: None,
            is_viewer_screen_requestable: false,
            prompt_card: None,
            notification_history: NotificationHistory::from_client_id(client_id),
            queued_download_answers: Vec::new(),
            queued_viewer_open_answers: Vec::new(),
            queued_viewer_socket_answers: Vec::new(),
            queued_clipboard_read_answers: Vec::new(),
            queued_forward_start_answers: Vec::new(),
            queued_waiting_edit_answers: Vec::new(),
            queued_waiting_summary_answer: None,
            answered_can_server_act_on_viewer: None,
            answered_move_request: None,
            reported_is_terminal_focused: None,
            is_output_terminal: false,
            _terminal_cleanup_guard: terminal_cleanup_guard,
        }
    }

    /// Apply one reading of this viewer's config files: `koshi.kdl`'s
    /// viewer-owned sections, the color theme, and `keybinding.kdl`. Each
    /// file's reading resolves against the layer of that file that runs now
    /// ([`ConfigFileReading::resolve_running_layer`]): an absent file gives
    /// its built-in defaults, and a refused file keeps the running layer.
    ///
    /// App settings and colors are typed values and always apply. A
    /// `keybinding.kdl` that parsed into a layer other than the running one,
    /// and other than the layer this viewer refused last, is checked for
    /// conflicts against this viewer's action table. A `keybinding.kdl` that
    /// parsed into the running layer clears the refused layer, so the next
    /// reading of that refused layer is checked again. A
    /// [`KeymapVerdict::Apply`] runs it: the keymap is built again from it,
    /// and the sequence being typed is dropped. Any other verdict keeps the
    /// running keymap, and the layer is refused from then on. An absent
    /// `keybinding.kdl` puts the keymap back on the built-ins, and drops the
    /// sequence being typed when the running keymap was the user's.
    ///
    /// Returns the conflict report of the check, and `None` when no check ran.
    pub fn apply_config_reading(
        &mut self,
        viewer_config_reading: ViewerConfigReading,
    ) -> Option<ConflictReport> {
        let ViewerConfigReading {
            app_config_reading,
            theme_config_reading,
            keybindings_config_reading,
            ..
        } = viewer_config_reading;
        if let ConfigFileReading::Parsed(keybindings_config_layer) = &keybindings_config_reading {
            if Some(keybindings_config_layer) == self.config_layers.find_keybindings_config_layer()
            {
                self.refused_keybindings_config_layer = None;
            }
        }
        let keybindings_config_layer = match keybindings_config_reading {
            ConfigFileReading::Parsed(keybindings_config_layer)
                if Some(&keybindings_config_layer)
                    != self.config_layers.find_keybindings_config_layer()
                    && Some(&keybindings_config_layer)
                        != self.refused_keybindings_config_layer.as_ref() =>
            {
                keybindings_config_layer
            }
            ConfigFileReading::Parsed(_) | ConfigFileReading::Refused => {
                let config_layers = self.config_layers.resolve_running_layers(
                    app_config_reading,
                    theme_config_reading,
                    ConfigFileReading::Refused,
                );
                self.set_config_layers(config_layers, None);
                return None;
            }
            ConfigFileReading::Absent => {
                self.refused_keybindings_config_layer = None;
                let config_layers = self.config_layers.resolve_running_layers(
                    app_config_reading,
                    theme_config_reading,
                    ConfigFileReading::Absent,
                );
                self.set_config_layers(config_layers, None);
                return None;
            }
        };
        let user_mode_bindings_by_name = keybindings_config_layer.mode_bindings_by_name.clone();
        let tentative_config_layers = self.config_layers.resolve_running_layers(
            app_config_reading.clone(),
            theme_config_reading.clone(),
            ConfigFileReading::Parsed(keybindings_config_layer.clone()),
        );
        let tentative_client_config = tentative_config_layers.resolve_effective_client_config();
        let keymap_layers = build_keymap_layers(
            user_mode_bindings_by_name,
            tentative_client_config.keybindings.leader,
        );
        let conflict_report = detect_conflicts(
            &keymap_layers,
            tentative_client_config.keybindings.leader,
            tentative_client_config.keybindings.unlock_alternative,
            tentative_client_config.keybindings.maximum_chord_depth,
            &self.registry,
        );
        if conflict_report.get_verdict() != KeymapVerdict::Apply {
            self.refused_keybindings_config_layer = Some(keybindings_config_layer);
            let config_layers = self.config_layers.resolve_running_layers(
                app_config_reading,
                theme_config_reading,
                ConfigFileReading::Refused,
            );
            self.set_config_layers(config_layers, None);
            return Some(conflict_report);
        }
        self.refused_keybindings_config_layer = None;
        self.set_config_layers(tentative_config_layers, Some(keymap_layers));
        Some(conflict_report)
    }

    /// [`apply_config_reading`](Self::apply_config_reading) for a reading
    /// taken while this viewer is attached. `image-support`,
    /// `max-frames-per-second` and `remote-link-timeout-ms` keep the values
    /// this attachment started with.
    pub(crate) fn apply_reloaded_config_reading(
        &mut self,
        viewer_config_reading: ViewerConfigReading,
    ) -> Option<ConflictReport> {
        let supports_image_protocols = self.client_config.supports_image_protocols;
        let max_frames_per_second = self.client_config.max_frames_per_second;
        let remote_link_timeout_ms = self.client_config.remote_link_timeout_ms;
        let conflict_report = self.apply_config_reading(viewer_config_reading);
        self.client_config.supports_image_protocols = supports_image_protocols;
        self.client_config.max_frames_per_second = max_frames_per_second;
        self.client_config.remote_link_timeout_ms = remote_link_timeout_ms;
        conflict_report
    }

    /// Run on `config_layers`: fold the viewer settings from them and resolve
    /// the chrome colors. `applied_keymap_layers` are the keymap layers of a
    /// `keybinding.kdl` that passed its conflict check: the keymap is built
    /// from them, and the sequence being typed is dropped. With `None`, a
    /// keybinding layer that went away puts the keymap back on the built-ins
    /// and drops the sequence being typed, and an unchanged one keeps both.
    /// Layers that differ from the running ones add one to the config
    /// revision ([`get_config_revision`](Self::get_config_revision)) and
    /// build the rows of an open keybinding hint popup again
    /// ([`rebuild_keybinding_hint_popup_content`](Self::rebuild_keybinding_hint_popup_content)).
    fn set_config_layers(
        &mut self,
        config_layers: ConfigLayers,
        applied_keymap_layers: Option<Vec<KeymapLayer>>,
    ) {
        let is_config_changed = config_layers != self.config_layers;
        let has_keybindings_layer_gone = config_layers.find_keybindings_config_layer().is_none()
            && self.config_layers.find_keybindings_config_layer().is_some();
        self.client_config = config_layers.resolve_effective_client_config();
        let color_depth = self.theme.color_depth;
        self.theme = Theme {
            border_glyph_set: self.theme.border_glyph_set,
            ..theme::resolve_theme(&self.client_config.theme)
        };
        self.theme.reduce_colors(color_depth);
        self.config_layers = config_layers;
        if let Some(keymap_layers) = applied_keymap_layers {
            self.keymap_catalog = KeymapHintCatalog::from_keymap_layers_config_and_registry(
                &keymap_layers,
                &self.client_config.keybindings,
                &self.registry,
            );
            self.pending_key_sequence = None;
        } else if has_keybindings_layer_gone {
            self.keymap_catalog = KeymapHintCatalog::from_registry(&self.registry);
            self.pending_key_sequence = None;
        }
        if is_config_changed {
            self.config_revision += 1;
            self.rebuild_keybinding_hint_popup_content();
        }
    }

    /// The count of changes to this viewer's config layers: `0` at start, and
    /// one more for each reading that changes a layer.
    #[must_use]
    pub(crate) fn get_config_revision(&self) -> u64 {
        self.config_revision
    }

    /// This client's identifier.
    #[must_use]
    pub fn get_client_id(&self) -> ClientId {
        self.client_id
    }

    /// Whether a notification entry asks this viewer a question of its
    /// session or its server.
    pub(crate) fn has_waiting_question(&self) -> bool {
        self.notification_history.has_session_question_entry()
    }

    /// Record `client_id`, the identifier the session minted for this viewer's
    /// current attach.
    /// Every command this viewer submits afterwards carries it, and every entry
    /// this viewer posts afterwards goes to a notification queue it owns.
    pub fn set_client_id(&mut self, client_id: ClientId) {
        if self.client_id != client_id && !self.is_placement_confirmation_pending() {
            self.clear_placement_draft();
        }
        self.client_id = client_id;
        self.notification_history.set_client_id(client_id);
    }

    /// Name `server_label` on the tabline as the server that runs the session.
    pub(crate) fn set_server_label(&mut self, server_label: &str) {
        if self.server_label.as_deref() != Some(server_label) {
            self.server_label = Some(Arc::from(server_label));
        }
    }

    /// Record whether this viewer holds a link to its session. The tabline
    /// draws `RECONNECTING (attempt 4, retry in 8s)` for
    /// `LinkStatus::Redialing(Reconnecting { attempt: 4, retry_in_seconds: Some(8) })`.
    ///
    /// Pane placement mode, the move chooser, and floating pane move mode own
    /// the keyboard only while the viewer is
    /// [`LinkStatus::Linked`]. A status other than `Linked` closes the
    /// floating pane tray and the notification center
    /// ([`close_link_bound_input_modes`](Self::close_link_bound_input_modes)).
    /// A change that moves the
    /// keyboard between one of their keymaps and the base keymap drops an open
    /// key sequence, and no pane receives its chords.
    pub(crate) fn set_link_status(&mut self, link_status: LinkStatus) {
        self.reconnected_tag_hidden_at = None;
        self.no_answer_seconds = None;
        let previous_active_input_mode = self.get_active_input_mode();
        self.link_status = link_status;
        if link_status != LinkStatus::Linked {
            self.close_link_bound_input_modes();
        }
        if self.get_active_input_mode() != previous_active_input_mode {
            self.pending_key_sequence = None;
        }
    }

    /// Draw `RECONNECTED` on the tabline from `joined_at` until
    /// [`RECONNECTED_TAG_DURATION`] after it. A later
    /// [`set_link_status`](Self::set_link_status) takes the tag away.
    pub(crate) fn show_reconnected_tag(&mut self, joined_at: Instant) {
        self.reconnected_tag_hidden_at = Some(joined_at + RECONNECTED_TAG_DURATION);
    }

    /// Take the `RECONNECTED` tag away once `current_time` reaches the time
    /// [`show_reconnected_tag`](Self::show_reconnected_tag) set.
    pub(crate) fn hide_expired_reconnected_tag(&mut self, current_time: Instant) {
        if self
            .reconnected_tag_hidden_at
            .is_some_and(|hidden_at| hidden_at <= current_time)
        {
            self.reconnected_tag_hidden_at = None;
        }
    }

    /// How long from `current_time` until the `RECONNECTED` tag goes, or
    /// `None` while the tabline does not draw it.
    #[must_use]
    pub(crate) fn compute_next_reconnected_tag_wakeup(
        &self,
        current_time: Instant,
    ) -> Option<Duration> {
        self.reconnected_tag_hidden_at
            .map(|hidden_at| hidden_at.saturating_duration_since(current_time))
    }

    /// Draw `no answer for 5s` on the tabline for `Some(5)`, in place of
    /// `RECONNECTED`. `None` takes the tag away.
    pub(crate) fn set_no_answer_seconds(&mut self, no_answer_seconds: Option<u32>) {
        self.no_answer_seconds = no_answer_seconds;
    }

    /// The link tag the tabline draws while this viewer holds its link.
    fn find_linked_tag(&self) -> Option<LinkedTag> {
        if let Some(waited_seconds) = self.no_answer_seconds {
            return Some(LinkedTag::NoAnswer { waited_seconds });
        }
        self.reconnected_tag_hidden_at
            .map(|_| LinkedTag::Reconnected)
    }

    /// Close the floating pane tray and the notification center
    /// ([`close_notification_center`](Self::close_notification_center)): the
    /// local input modes that end with the link to the session. Pane
    /// placement mode, the move chooser, floating pane move mode, and the
    /// keybinding hint popup stay on. A center that opened for a question
    /// holds back the keys pressed while the screen still draws it
    /// ([`is_key_for_closed_center`](Self::is_key_for_closed_center)).
    pub(crate) fn close_link_bound_input_modes(&mut self) {
        self.close_floating_pane_tray();
        self.close_notification_center_of_ended_question();
        self.close_notification_center();
        self.close_session_list();
    }

    /// The client's own outer-terminal size in cells.
    #[must_use]
    pub fn get_viewport_size(&self) -> Size {
        self.viewport_size
    }

    /// Record the outer terminal's new size. The caller also reports the
    /// resize to the session, which owns the reconciled tab sizes. A size
    /// with no room for the keybinding hint popup closes it: a resize to
    /// `12x30` closes it. Any other size that changes the popup's text width
    /// builds the open popup's rows again for that width.
    pub fn set_viewport_size(&mut self, viewport_size: Size) {
        // A resized terminal no longer shows the frame drawn before.
        if self.viewport_size != viewport_size {
            self.record_painted_notification_center(false, Instant::now());
        }
        self.viewport_size = viewport_size;
        self.fit_keybinding_hint_popup_to_viewport();
        if self.session_list.is_some() {
            self.fit_session_list_to_viewport();
        }
    }

    /// Record the session that supplies the current event stream. Another
    /// session than the one recorded drops the unsent placement draft and
    /// closes the floating pane tray.
    pub(crate) fn set_session_id(&mut self, session_id: SessionId) {
        if self.session_id != Some(session_id) {
            self.clear_placement_draft();
            self.close_floating_pane_tray();
        }
        self.session_id = Some(session_id);
    }

    /// Apply the viewer state `render_snapshot` carries, in this order:
    /// whether the snapshot settles this viewer's placement confirmation by
    /// naming it (`settle_placement_command`), whether it settles a sent
    /// floating pane move by naming it (`settle_floating_pane_move`), the
    /// active tab with its focused pane and tab list, the lock mode, the
    /// tab-strip peek, whether mouse-select is on, and the placement preview
    /// (`update_placement_preview`). A tab-strip peek made on another tab is
    /// dropped. The settled placement, the active tab,
    /// the lock mode, mouse-select, and an unavailable preview can end pane
    /// placement mode or clear its target. The settled move can end floating
    /// pane move mode, and a lock mode or mouse-select change ends the move
    /// chooser and floating pane move mode that waits for no move, as
    /// `settle_placement_command`,
    /// `settle_floating_pane_move`, `set_frame_view`,
    /// [`set_lock_mode`](Self::set_lock_mode),
    /// [`set_mouse_selection_enabled`](Self::set_mouse_selection_enabled), and
    /// `update_placement_preview` describe.
    ///
    /// The lock mode is taken only when no lock command is pending, or when
    /// the snapshot names the pending one as the last settled lock command,
    /// which the session ran or refused; the pending command is then cleared.
    /// Example: after `<C-l>` sends lock command `A` and shows `Locked`, a
    /// snapshot with `Normal` that names no lock command leaves `Locked`, and
    /// the next snapshot that names `A` sets its own lock mode.
    pub fn apply_render_snapshot(&mut self, render_snapshot: &RenderSnapshot) {
        self.settle_placement_command(
            render_snapshot
                .client_snapshot
                .last_applied_placement_command_id,
        );
        let is_placement_reconciled = self.placement_state.needs_placement_reconciliation;
        self.settle_floating_pane_move(
            render_snapshot
                .client_snapshot
                .last_applied_floating_pane_move_command_id,
        );
        self.set_frame_view(
            render_snapshot.client_snapshot.active_tab_id,
            render_snapshot.client_snapshot.focused_pane_id,
            render_snapshot.client_snapshot.active_tab_focused_pane_id,
            render_snapshot
                .session_snapshot
                .tabs_metadata
                .iter()
                .map(|tab_metadata| tab_metadata.tab_id)
                .collect(),
        );
        let is_lock_command_pending = self.pending_lock_command_id.is_some()
            && self.pending_lock_command_id
                != render_snapshot.client_snapshot.last_settled_lock_command_id;
        if !is_lock_command_pending {
            self.pending_lock_command_id = None;
            self.set_lock_mode(render_snapshot.client_snapshot.lock_mode);
        }
        self.note_active_tab(render_snapshot.client_snapshot.active_tab_id);
        self.set_mouse_selection_enabled(
            render_snapshot.client_snapshot.is_mouse_selection_enabled,
        );
        self.update_placement_preview(
            render_snapshot.placement_preview.as_ref(),
            is_placement_reconciled,
        );
    }

    /// The input fields of the newest frame this viewer wrote to its terminal,
    /// which the screen still shows: what an attach after a lost connection
    /// names. `None` before the first frame.
    pub(crate) fn get_painted_input_view(&self) -> Option<PaintedInputView> {
        self.painted_input_view
    }

    /// Record `painted_input_view`, the input fields of a frame just written
    /// to the terminal at `created_at`. The input read clock takes its move
    /// count, which each read after this call carries
    /// ([`InputReadClock::set_painted_input_pane_moved_by_others_count`]).
    /// One `Warning` from koshi, [`DROPPED_INPUT_NOTIFICATION_TEXT`], is posted
    /// for each request its dropped count rises by over the last recorded
    /// frame's, `0` before the first
    /// ([`post_core_notification`](Self::post_core_notification)). A count
    /// that does not rise posts nothing, and a rise above `u32::MAX` posts
    /// `u32::MAX`.
    ///
    /// Example: a frame with dropped count `5` after a frame with dropped
    /// count `0` posts one entry with `repeat_count` 5.
    pub(crate) fn record_painted_input_view(
        &mut self,
        painted_input_view: PaintedInputView,
        created_at: SystemTime,
    ) {
        let last_dropped_input_request_count = self
            .painted_input_view
            .map_or(0, |last_painted_input_view| {
                last_painted_input_view.dropped_input_request_count
            });
        let new_dropped_request_count = painted_input_view
            .dropped_input_request_count
            .saturating_sub(last_dropped_input_request_count);
        self.painted_input_view = Some(painted_input_view);
        self.input_read_clock
            .set_painted_input_pane_moved_by_others_count(
                painted_input_view.input_pane_moved_by_others_count,
            );
        let Some(post_count) =
            NonZeroU32::new(u32::try_from(new_dropped_request_count).unwrap_or(u32::MAX))
        else {
            return;
        };
        self.post_core_notification(
            NotificationSeverity::Warning,
            DROPPED_INPUT_NOTIFICATION_TEXT,
            post_count,
            created_at,
        );
    }

    /// Copy every field [`apply_render_snapshot`](Self::apply_render_snapshot)
    /// and [`update_pointer_hover_for_frame`](Self::update_pointer_hover_for_frame)
    /// change. The accepted placement preview is shared, not copied.
    pub(crate) fn build_viewer_restore_point(&self) -> ViewerRestorePoint {
        ViewerRestorePoint {
            lock_mode: self.lock_mode,
            pending_lock_command_id: self.pending_lock_command_id,
            is_mouse_selection_enabled: self.is_mouse_selection_enabled,
            pending_key_sequence: self.pending_key_sequence.clone(),
            tabline_peek: self.tabline_peek,
            active_tab_id: self.active_tab_id,
            focused_pane_id: self.focused_pane_id,
            active_tab_focused_pane_id: self.active_tab_focused_pane_id,
            visible_tab_ids: self.visible_tab_ids.clone(),
            placement_state: self.placement_state.clone(),
            pane_move_mode: self.pane_move_mode,
            sent_floating_pane_move: self.sent_floating_pane_move,
            floating_pane_tray: self.floating_pane_tray,
            notification_center_state: self.notification_history.get_notification_center_state(),
            pointer_hover: self.pointer_hover,
        }
    }

    /// Put back every field `viewer_restore_point` copied.
    pub(crate) fn restore_viewer(&mut self, viewer_restore_point: ViewerRestorePoint) {
        let ViewerRestorePoint {
            lock_mode,
            pending_lock_command_id,
            is_mouse_selection_enabled,
            pending_key_sequence,
            tabline_peek,
            active_tab_id,
            focused_pane_id,
            active_tab_focused_pane_id,
            visible_tab_ids,
            placement_state,
            pane_move_mode,
            sent_floating_pane_move,
            floating_pane_tray,
            notification_center_state,
            pointer_hover,
        } = viewer_restore_point;
        self.lock_mode = lock_mode;
        self.pending_lock_command_id = pending_lock_command_id;
        self.is_mouse_selection_enabled = is_mouse_selection_enabled;
        self.pending_key_sequence = pending_key_sequence;
        self.tabline_peek = tabline_peek;
        self.active_tab_id = active_tab_id;
        self.focused_pane_id = focused_pane_id;
        self.active_tab_focused_pane_id = active_tab_focused_pane_id;
        self.visible_tab_ids = visible_tab_ids;
        self.placement_state = placement_state;
        self.pane_move_mode = pane_move_mode;
        self.sent_floating_pane_move = sent_floating_pane_move;
        self.floating_pane_tray = floating_pane_tray;
        self.notification_history
            .set_notification_center_state(notification_center_state);
        self.pointer_hover = pointer_hover;
    }

    /// Record the view carried by the newest painted frame: its active tab,
    /// its focused pane, the focused pane in its active tab, and its tab ids.
    ///
    /// A frame that focuses the placement source pane sets the source tab to
    /// the frame's active tab: after `pane-123` moves from tab `#1` to tab
    /// `#2`, its accepted frame focuses it in `#2`, so closing `#1` leaves pane
    /// placement mode on.
    pub(crate) fn set_frame_view(
        &mut self,
        active_tab_id: TabId,
        focused_pane_id: Option<PaneId>,
        active_tab_focused_pane_id: Option<PaneId>,
        visible_tab_ids: Vec<TabId>,
    ) {
        let has_active_tab_changed = self.active_tab_id != Some(active_tab_id);
        let has_focused_pane_changed = self.focused_pane_id != focused_pane_id;
        let has_visible_tab_list_changed = self.visible_tab_ids != visible_tab_ids;
        let is_reconciling_submitted_placement =
            self.placement_state.needs_placement_reconciliation;
        if is_reconciling_submitted_placement {
            self.clear_placement_draft();
        }
        if let Some(placement_mode) = self.placement_state.placement_mode.as_mut() {
            if let Some(source_tab_id) = placement_mode.source_tab_id.as_mut() {
                if focused_pane_id == Some(placement_mode.source_pane_id) {
                    *source_tab_id = active_tab_id;
                }
            }
        }
        let should_cancel_placement = self.is_placement_mode_active()
            && !is_reconciling_submitted_placement
            && (has_active_tab_changed
                || (has_focused_pane_changed && !self.is_placement_source_pane(focused_pane_id))
                || (has_visible_tab_list_changed
                    && !visible_tab_ids.is_empty()
                    && self
                        .placement_state
                        .placement_mode
                        .as_ref()
                        .and_then(|placement_mode| placement_mode.source_tab_id)
                        .is_some_and(|source_tab_id| !visible_tab_ids.contains(&source_tab_id))));
        if should_cancel_placement {
            self.cancel_placement_mode();
        }
        self.active_tab_id = Some(active_tab_id);
        self.focused_pane_id = focused_pane_id;
        self.active_tab_focused_pane_id = active_tab_focused_pane_id;
        self.visible_tab_ids = visible_tab_ids;
    }

    /// Settle the placement confirmation that waits for the session when the
    /// newest frame names it as `last_applied_placement_command_id`: that frame
    /// shows the placement, and [`set_frame_view`](Self::set_frame_view)
    /// reconciles it.
    ///
    /// - Pane placement mode that lasts until Esc stays on with no target while
    ///   `stay-in-pane-placement-mode-after-placement` is `#true`, and ends
    ///   while it is `#false`.
    /// - Pane placement mode opened by a pane-handle drag
    ///   ([`PlacementModeLifetime::UntilDragEnds`]) ends, whatever the setting
    ///   says.
    ///
    /// A frame that names another placement, or none, changes nothing: the
    /// confirmation stays pending until the session rejects it or a frame
    /// names it.
    fn settle_placement_command(&mut self, last_applied_placement_command_id: Option<CommandId>) {
        let Some(pending_placement_command_id) = self.get_pending_placement_command_id() else {
            return;
        };
        if last_applied_placement_command_id != Some(pending_placement_command_id) {
            return;
        }
        let is_placement_mode_active = self.is_placement_mode_active();
        let should_stay_in_pane_placement_mode = self
            .client_config
            .should_stay_in_pane_placement_mode_after_placement;
        self.clear_placement_draft();
        if is_placement_mode_active && !should_stay_in_pane_placement_mode {
            self.cancel_placement_mode();
        }
        self.placement_state.needs_placement_reconciliation = true;
    }

    /// Hold `placement_preview`, the preview the newest frame carries, when it
    /// names the source pane and the destination tab of pane placement mode.
    /// Any other preview, or none, leaves this viewer holding no preview.
    ///
    /// - An unavailable preview ends pane placement mode
    ///   ([`cancel_placement_mode`](Self::cancel_placement_mode)).
    /// - An available preview sets the mode's source tab to the tab that
    ///   holds the source pane, or to `None` for a floating source pane.
    /// - A preview that differs from the one held clears a target that the
    ///   session refuses in it ([`PlacementSnapshot::build_placed_preview`]).
    ///   A target the session accepts in it stays selected.
    /// - A preview that differs from the one held, or a frame that reconciles
    ///   this viewer's placement confirmation (`is_placement_reconciled`),
    ///   selects the whole destination tab
    ///   ([`select_whole_tab_insertion_target`]).
    ///
    /// Two previews with equal values count as the same preview.
    ///
    /// [`select_whole_tab_insertion_target`]: Self::select_whole_tab_insertion_target
    fn update_placement_preview(
        &mut self,
        placement_preview: Option<&Arc<PlacementPreview>>,
        is_placement_reconciled: bool,
    ) {
        let placement_preview_target = self.find_placement_preview_target();
        let placement_preview = placement_preview
            .filter(|placement_preview| {
                let (source_pane_id, destination_tab_id) = placement_preview.get_placement_target();
                placement_preview_target
                    == Some(PanePlacementPreviewTarget {
                        source_pane_id,
                        destination_tab_id,
                    })
            })
            .cloned();
        let is_preview_changed = placement_preview.as_ref() != self.find_held_placement_preview();
        if is_preview_changed || placement_preview.is_none() {
            self.placement_state.placement_preview = placement_preview;
        }
        if self.cancel_placement_mode_if_preview_unavailable() {
            return;
        }
        if is_preview_changed {
            self.apply_changed_placement_preview();
        }
        if is_preview_changed || is_placement_reconciled {
            self.select_whole_tab_insertion_target();
        }
    }

    /// End pane placement mode when the held preview is unavailable
    /// ([`PlacementPreview::Unavailable`]), and return whether it did. A
    /// placement confirmation that waits for the session keeps the mode on
    /// ([`cancel_placement_mode`](Self::cancel_placement_mode)).
    fn cancel_placement_mode_if_preview_unavailable(&mut self) -> bool {
        let is_preview_unavailable = self
            .find_held_placement_preview()
            .is_some_and(|placement_preview| placement_preview.find_placement_snapshot().is_none());
        if !is_preview_unavailable || self.is_placement_confirmation_pending() {
            return false;
        }
        self.cancel_placement_mode();
        true
    }

    /// Apply the held preview, new to this viewer, to pane placement mode: the
    /// mode's source tab becomes the tab that holds the source pane, or `None`
    /// for a floating source pane, and a target that the session refuses in
    /// the preview ([`Self::update_placement_target_outcome`]) clears. A
    /// target that waits for the session stays. Does nothing with no
    /// available preview.
    fn apply_changed_placement_preview(&mut self) {
        let Some(placement_snapshot) = self.get_placement_snapshot() else {
            return;
        };
        let source_tab_id = placement_snapshot
            .find_source_tab_snapshot()
            .map(|source_tab_snapshot| source_tab_snapshot.tab_snapshot.tab_id);
        self.update_placement_target_outcome();
        let is_target_refused = self.find_placement_refusal().is_some();
        let Some(placement_mode) = self.placement_state.placement_mode.as_mut() else {
            return;
        };
        placement_mode.source_tab_id = source_tab_id;
        if is_target_refused && placement_mode.pending_placement_command_id.is_none() {
            placement_mode.placement_target = None;
        }
    }

    /// Enter local placement mode for the focused pane in the active tab,
    /// until Esc, also while a floating pane takes this viewer's input. The
    /// preview starts on the active tab: `<C-p> m` on tab `#1` of `[#1, #2]`
    /// previews `#1`. Returns `false`, changing nothing, when placement mode
    /// is already on, a placement waits for the session, floating pane move
    /// mode waits for the move it sent, or the active tab focuses no pane.
    pub(crate) fn begin_placement_mode(&mut self) -> bool {
        let (Some(source_pane_id), Some(source_tab_id)) =
            (self.active_tab_focused_pane_id, self.active_tab_id)
        else {
            return false;
        };
        self.open_placement_mode(
            source_pane_id,
            source_tab_id,
            PlacementModeLifetime::UntilCancelled,
        )
    }

    /// Enter local placement mode for `source_pane_id` from a press on its
    /// painted placement handle, until the drag ends. Returns `false`,
    /// changing nothing, when placement mode is already on, a placement waits
    /// for the session, or floating pane move mode waits for the move it sent.
    pub(crate) fn begin_mouse_placement_mode(
        &mut self,
        source_pane_id: PaneId,
        source_tab_id: TabId,
    ) -> bool {
        self.open_placement_mode(
            source_pane_id,
            source_tab_id,
            PlacementModeLifetime::UntilDragEnds,
        )
    }

    /// Start a placement of `source_pane_id`, held in the layout of
    /// `source_tab_id`, that previews that tab with no target, ends the move
    /// chooser or floating pane move mode, drops any open key sequence, tab
    /// hover, placement draft, and every gesture a held button drives
    /// ([`end_held_mouse_gestures`](Self::end_held_mouse_gestures)), and
    /// returns `true`. Returns `false`, changing nothing, when placement mode
    /// is already on, a placement waits for the session, or floating pane move
    /// mode waits for the move it sent.
    fn open_placement_mode(
        &mut self,
        source_pane_id: PaneId,
        source_tab_id: TabId,
        placement_mode_lifetime: PlacementModeLifetime,
    ) -> bool {
        if self.is_placement_mode_active()
            || self.is_placement_confirmation_pending()
            || self.is_floating_pane_move_pending()
        {
            return false;
        }
        self.placement_state.placement_mode = Some(PlacementMode {
            source_pane_id,
            source_tab_id: Some(source_tab_id),
            destination_tab_id: source_tab_id,
            placement_direction: Direction::Right,
            placement_target: None,
            pending_placement_command_id: None,
        });
        self.placement_state.placement_mode_lifetime = placement_mode_lifetime;
        self.pane_move_mode = None;
        self.end_held_mouse_gestures();
        self.pending_key_sequence = None;
        self.clear_placement_draft();
        true
    }

    /// Whether this viewer's keyboard or active mouse drag belongs to placement.
    #[must_use]
    pub(crate) fn is_placement_mode_active(&self) -> bool {
        self.placement_state
            .placement_mode
            .as_ref()
            .is_some_and(|placement_mode| {
                placement_mode.pending_placement_command_id.is_none()
                    || self.placement_state.placement_mode_lifetime
                        == PlacementModeLifetime::UntilCancelled
            })
    }

    /// Return whether pane placement draws its subdued panes and in-pane messages,
    /// with no hover tint and no placement handle.
    /// It stays `true` while a submitted placement command waits for the
    /// session's answer.
    #[must_use]
    pub(crate) fn is_pane_placement_visible(&self) -> bool {
        self.is_placement_mode_active() || self.is_placement_confirmation_pending()
    }

    /// Return whether `focused_pane_id` names the source pane of the active
    /// placement. A mouse pickup of `pane-123` focuses `pane-123`, so
    /// `Some(pane-123)` returns `true`. `None` returns `false`.
    #[must_use]
    fn is_placement_source_pane(&self, focused_pane_id: Option<PaneId>) -> bool {
        self.placement_state
            .placement_mode
            .as_ref()
            .is_some_and(|placement_mode| focused_pane_id == Some(placement_mode.source_pane_id))
    }

    /// The checked target currently selected by placement mode.
    #[must_use]
    pub(crate) fn get_placement_target(&self) -> Option<&TiledPlacementTarget> {
        self.placement_state
            .placement_mode
            .as_ref()
            .and_then(|placement_mode| placement_mode.placement_target.as_ref())
    }

    /// Return the pane selected as the source of the active placement.
    #[must_use]
    pub(crate) fn get_placement_source_pane_id(&self) -> Option<PaneId> {
        self.placement_state
            .placement_mode
            .as_ref()
            .map(|placement_mode| placement_mode.source_pane_id)
    }

    /// Return the tab selected as the active placement destination.
    #[must_use]
    pub(crate) fn get_placement_destination_tab_id(&self) -> Option<TabId> {
        self.placement_state
            .placement_mode
            .as_ref()
            .map(|placement_mode| placement_mode.destination_tab_id)
    }

    /// Select a placement destination tab without changing session focus.
    /// Clear the prior target and the tab hover; the held preview names the
    /// prior tab and no longer counts. Keep an active drag and its insertion
    /// choice. Does nothing while a placement waits for the session, with no
    /// placement mode, or when `destination_tab_id` is already the
    /// destination.
    pub(crate) fn select_placement_destination_tab(&mut self, destination_tab_id: TabId) {
        if self.is_placement_confirmation_pending() {
            return;
        }
        let Some(placement_mode) = self.placement_state.placement_mode.as_mut() else {
            return;
        };
        if placement_mode.destination_tab_id == destination_tab_id {
            return;
        }
        placement_mode.destination_tab_id = destination_tab_id;
        placement_mode.placement_target = None;
        self.placement_state.placement_tab_hover = None;
    }

    /// Start or clear the placement tab hover under the pointer.
    pub(crate) fn update_placement_tab_hover(
        &mut self,
        hovered_tab_id: Option<TabId>,
        current_time: Instant,
    ) {
        if !self.is_placement_mode_active() {
            self.placement_state.placement_tab_hover = None;
            return;
        }
        match hovered_tab_id {
            Some(tab_id)
                if self
                    .placement_state
                    .placement_tab_hover
                    .is_some_and(|placement_tab_hover| placement_tab_hover.tab_id == tab_id) => {}
            Some(tab_id) => {
                self.placement_state.placement_tab_hover = Some(PlacementTabHover {
                    tab_id,
                    entered_at: current_time,
                    is_destination_tab_selected: false,
                });
            }
            None => self.placement_state.placement_tab_hover = None,
        }
    }

    /// Return the time until the current placement tab hover selects its tab
    /// as the destination. While an input event this terminal's input thread
    /// read has not reached the loop ([`InputReadClock::has_untaken_input`]),
    /// the answer is `None`: that event's arrival wakes the loop.
    #[must_use]
    pub(crate) fn compute_next_placement_tab_hover_wakeup(
        &self,
        current_time: Instant,
    ) -> Option<Duration> {
        if self.input_read_clock.has_untaken_input() {
            return None;
        }
        let placement_tab_hover = self.placement_state.placement_tab_hover?;
        (!placement_tab_hover.is_destination_tab_selected).then(|| {
            placement_tab_hover
                .entered_at
                .checked_add(PLACEMENT_TAB_HOVER_DELAY_DURATION)
                .map_or(Duration::ZERO, |preview_time| {
                    preview_time.saturating_duration_since(current_time)
                })
        })
    }

    /// Select the tab under a placement tab hover as the destination once the
    /// hover has lasted
    /// [`PLACEMENT_TAB_HOVER_DELAY_DURATION`] at `current_time`
    /// ([`select_placement_destination_tab`](Self::select_placement_destination_tab)).
    /// A hover selects its tab once.
    pub(crate) fn expire_placement_tab_hover(&mut self, current_time: Instant) {
        let Some(placement_tab_hover) = self.placement_state.placement_tab_hover.as_mut() else {
            return;
        };
        let Some(selection_time) = placement_tab_hover
            .entered_at
            .checked_add(PLACEMENT_TAB_HOVER_DELAY_DURATION)
        else {
            return;
        };
        if placement_tab_hover.is_destination_tab_selected || current_time < selection_time {
            return;
        }
        placement_tab_hover.is_destination_tab_selected = true;
        let destination_tab_id = placement_tab_hover.tab_id;
        self.select_placement_destination_tab(destination_tab_id);
    }

    /// Select `source_pane_id` in `source_tab_id` as the pane to place, without
    /// changing session focus, and return `true`. The held preview names the
    /// prior pane and no longer counts. Returns `false`, changing nothing,
    /// while a placement waits for the session, with no placement mode, or
    /// when `source_pane_id` is already the source pane, in any tab.
    pub(crate) fn select_placement_source_pane(
        &mut self,
        source_pane_id: PaneId,
        source_tab_id: TabId,
    ) -> bool {
        if self.is_placement_confirmation_pending() {
            return false;
        }
        let Some(placement_mode) = self.placement_state.placement_mode.as_mut() else {
            return false;
        };
        if placement_mode.source_pane_id == source_pane_id {
            return false;
        }
        placement_mode.source_pane_id = source_pane_id;
        placement_mode.source_tab_id = Some(source_tab_id);
        if !self
            .visible_tab_ids
            .contains(&placement_mode.destination_tab_id)
        {
            placement_mode.destination_tab_id = source_tab_id;
        }
        placement_mode.placement_target = None;
        self.placement_state.placement_drag = None;
        true
    }

    /// Record the start of a viewer-owned placement drag.
    pub(crate) fn begin_placement_drag(&mut self, start_position: Point, is_insertion_drag: bool) {
        if self.is_placement_mode_active() && !self.is_placement_confirmation_pending() {
            self.placement_state.placement_drag = Some(PlacementDrag {
                start_position,
                has_pointer_moved: false,
                is_insertion_drag,
            });
        }
    }

    /// Return whether this viewer is dragging a pane for placement.
    pub(crate) fn is_placement_drag_active(&self) -> bool {
        self.placement_state.placement_drag.is_some()
    }

    /// Record movement away from the drag origin and return whether it has moved
    /// at least once during this drag.
    pub(crate) fn update_placement_drag_movement(&mut self, position: Point) -> bool {
        let Some(placement_drag) = self.placement_state.placement_drag.as_mut() else {
            return false;
        };
        placement_drag.has_pointer_moved |= placement_drag.start_position != position;
        placement_drag.has_pointer_moved
    }

    /// Return whether the active placement mode ends when its drag ends.
    #[must_use]
    pub(crate) fn should_placement_mode_end_with_drag(&self) -> bool {
        self.is_placement_mode_active()
            && self.placement_state.placement_mode_lifetime == PlacementModeLifetime::UntilDragEnds
    }

    /// End the viewer-owned placement drag.
    pub(crate) fn end_placement_drag(&mut self) {
        self.placement_state.placement_drag = None;
    }

    /// Whether the placement preview is loading: pane placement mode is on,
    /// and this viewer holds no preview of its source pane and destination tab
    /// yet.
    #[must_use]
    pub(crate) fn is_placement_preview_loading(&self) -> bool {
        self.placement_state.placement_mode.is_some()
            && self.find_held_placement_preview().is_none()
    }

    /// End pane placement mode and drop its preview, tab hover, open key
    /// sequence, and placement draft. Does nothing while a placement command
    /// waits for the session.
    pub(crate) fn cancel_placement_mode(&mut self) {
        if self.is_placement_confirmation_pending() {
            return;
        }
        self.placement_state.placement_mode = None;
        self.placement_state.placement_preview = None;
        self.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
        self.pending_key_sequence = None;
        self.clear_placement_draft();
    }

    /// Drop the tab hover, the drag, and any due reconciliation. A mode that
    /// lasts until its drag ends closes when a placement command is pending.
    /// Any other mode stays on with no target and no pending placement
    /// command.
    pub(crate) fn clear_placement_draft(&mut self) {
        self.placement_state.needs_placement_reconciliation = false;
        self.placement_state.placement_drag = None;
        self.placement_state.placement_tab_hover = None;
        let is_drag_confirmation_pending = self.is_placement_confirmation_pending()
            && self.placement_state.placement_mode_lifetime == PlacementModeLifetime::UntilDragEnds;
        if is_drag_confirmation_pending {
            self.placement_state.placement_mode = None;
            self.placement_state.placement_preview = None;
            self.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilCancelled;
        } else if let Some(placement_mode) = self.placement_state.placement_mode.as_mut() {
            placement_mode.placement_target = None;
            placement_mode.pending_placement_command_id = None;
        }
    }

    /// Return the id of the placement this client confirmed and the session
    /// has not yet answered, or `None` when no confirmation waits.
    fn get_pending_placement_command_id(&self) -> Option<CommandId> {
        self.placement_state
            .placement_mode
            .as_ref()
            .and_then(|placement_mode| placement_mode.pending_placement_command_id)
    }

    /// Return whether `command_id` is the placement this client confirmed and
    /// the session has not yet answered. Another viewer's placement returns
    /// `false`.
    pub(crate) fn is_pending_placement_command(&self, command_id: CommandId) -> bool {
        self.get_pending_placement_command_id() == Some(command_id)
    }

    /// Drop the command `command_id` names, which the session rejected: a sent
    /// floating pane move
    /// ([`reject_floating_pane_move`](Self::reject_floating_pane_move)), or
    /// the pending placement confirmation. A rejected lock command settles
    /// when a frame names it
    /// ([`apply_render_snapshot`](Self::apply_render_snapshot)).
    ///
    /// After a rejected confirmation, pane
    /// placement mode that lasts until Esc stays on with the preview it holds,
    /// and selects the whole destination tab
    /// ([`select_whole_tab_insertion_target`](Self::select_whole_tab_insertion_target));
    /// a mode that lasts until its drag ends closes. A held preview that is
    /// unavailable then ends the mode. Changes nothing when `command_id` names
    /// none of them.
    pub(crate) fn reject_sent_command(&mut self, command_id: CommandId) {
        if self.reject_floating_pane_move(command_id) {
            return;
        }
        if !self.is_pending_placement_command(command_id) {
            return;
        }
        self.clear_placement_draft();
        if !self.cancel_placement_mode_if_preview_unavailable() {
            self.select_whole_tab_insertion_target();
        }
    }

    /// Post one `Warning` from koshi to this viewer's own notification queue
    /// for `rejection_count` equal rejections in a row of commands the
    /// session rejected, the last arriving at `created_at`: the session's
    /// hint, or the reason when the rejection carries no hint, after the
    /// action the key fired when `fired_action` names one. The entry's
    /// `repeat_count` rises by `rejection_count`
    /// ([`post_core_notification`](Self::post_core_notification)).
    ///
    /// Example: `core:confirm-pane-placement` with the hint `Placement preview
    /// is stale. Confirm again.` posts `core:confirm-pane-placement: Placement
    /// preview is stale. Confirm again.`, `core:resize-pane-left` with no hint
    /// and [`RejectReason::MinimumSize`] posts `core:resize-pane-left: below
    /// minimum size`, and a mouse command with no hint and
    /// [`RejectReason::TargetGone`] posts `target no longer exists`.
    pub(crate) fn post_command_rejection(
        &mut self,
        fired_action: Option<&ActionReference>,
        reject_reason: RejectReason,
        help: Option<&str>,
        rejection_count: NonZeroU32,
        created_at: SystemTime,
    ) {
        let rejection_detail = match help {
            Some(help) => help.to_string(),
            None => reject_reason.to_string(),
        };
        let rejection_text = match fired_action {
            Some(fired_action) => format!("{fired_action}: {rejection_detail}"),
            None => rejection_detail,
        };
        self.post_core_notification(
            NotificationSeverity::Warning,
            &end_sentence(&rejection_text),
            rejection_count,
            created_at,
        );
    }

    /// Take the command rejections that the session held while this viewer's
    /// queue was full, as a `Resync` carries them, arriving at `created_at`.
    /// The history first counts `dropped_command_rejection_count` dropped
    /// entries ([`NotificationHistory::add_dropped_entries`]). Then each run
    /// of `held_command_rejections`, oldest first, posts one `Warning`
    /// ([`post_command_rejection`](Self::post_command_rejection)).
    ///
    /// Example: the runs `core:resize-pane-left` ×3 with
    /// [`RejectReason::MinimumSize`], then `core:resize-pane-right` ×1 with
    /// the same reason, post `core:resize-pane-left: below minimum size` ×3,
    /// then `core:resize-pane-right: below minimum size` ×1.
    ///
    /// # Errors
    /// [`NotificationTakeError::TooManyHeldRejections`] for more than
    /// [`MAX_QUEUED_NOTIFICATION_COUNT`] runs. The history stays as it was.
    pub(crate) fn take_held_command_rejections(
        &mut self,
        held_command_rejections: &[HeldCommandRejection],
        dropped_command_rejection_count: u64,
        created_at: SystemTime,
    ) -> Result<(), NotificationTakeError> {
        if held_command_rejections.len() > MAX_QUEUED_NOTIFICATION_COUNT {
            return Err(NotificationTakeError::TooManyHeldRejections {
                held_rejection_count: held_command_rejections.len(),
            });
        }
        self.notification_history
            .add_dropped_entries(dropped_command_rejection_count);
        for held_command_rejection in held_command_rejections {
            self.post_command_rejection(
                held_command_rejection.fired_action.as_ref(),
                held_command_rejection.reject_reason,
                held_command_rejection.help.as_deref(),
                held_command_rejection.repeat_count,
                created_at,
            );
        }
        Ok(())
    }

    /// This viewer's notification history: its own queue's entries, the
    /// entries it took from its session's queue, and what the viewer shows of
    /// them.
    #[must_use]
    pub(crate) fn get_notification_history(&self) -> &NotificationHistory {
        &self.notification_history
    }

    /// Record whether `koshi actions run` may work the session list and the
    /// notification center.
    pub(crate) fn set_viewer_screen_requestable(&mut self, is_requestable: bool) {
        self.is_viewer_screen_requestable = is_requestable;
    }

    /// Record whether the session runs on this viewer's machine
    /// ([`NotificationHistory::set_session_local`]).
    pub(crate) fn set_session_local(&mut self, is_session_local: bool) {
        self.notification_history
            .set_session_local(is_session_local);
    }

    /// Record whether this viewer's standard output is a terminal.
    pub(crate) fn set_output_terminal(&mut self, is_output_terminal: bool) {
        self.is_output_terminal = is_output_terminal;
    }

    /// Whether a placement confirmation awaits the session's answer.
    /// Releasing over `pane-123` keeps this true until the session rejects the
    /// placement, or a frame names it as the client's last applied placement.
    #[must_use]
    pub(crate) fn is_placement_confirmation_pending(&self) -> bool {
        self.get_pending_placement_command_id().is_some()
    }

    /// Mark a pending placement confirmation for reconciliation with the next
    /// frame. A resync, a restart, or a redial calls it: the session's answer
    /// to the confirmation may be lost. The next frame settles the
    /// confirmation when it names it (`settle_placement_command`), and else
    /// clears the placement draft ([`set_frame_view`](Self::set_frame_view)).
    pub(crate) fn prepare_placement_reconciliation(&mut self) {
        self.placement_state.needs_placement_reconciliation =
            self.is_placement_confirmation_pending();
    }

    /// The placement target this viewer previews: the source pane and the
    /// destination tab of pane placement mode, or `None` with no placement
    /// mode. The end of each attachment loop pass names it to the session
    /// (`SetPanePlacementPreview`) when it differs from the target named last
    /// on the link.
    #[must_use]
    pub(crate) fn find_placement_preview_target(&self) -> Option<PanePlacementPreviewTarget> {
        self.placement_state
            .placement_mode
            .as_ref()
            .map(|placement_mode| PanePlacementPreviewTarget {
                source_pane_id: placement_mode.source_pane_id,
                destination_tab_id: placement_mode.destination_tab_id,
            })
    }

    /// The held placement preview when it names the source pane and the
    /// destination tab of pane placement mode, or `None`.
    pub(crate) fn find_held_placement_preview(&self) -> Option<&Arc<PlacementPreview>> {
        let placement_preview_target = self.find_placement_preview_target()?;
        self.placement_state
            .placement_preview
            .as_ref()
            .filter(|placement_preview| {
                let (source_pane_id, destination_tab_id) = placement_preview.get_placement_target();
                placement_preview_target
                    == PanePlacementPreviewTarget {
                        source_pane_id,
                        destination_tab_id,
                    }
            })
    }

    /// The layouts of the held placement preview of pane placement mode's
    /// source pane and destination tab, or `None` while this viewer holds no
    /// available preview of them.
    #[must_use]
    pub fn get_placement_snapshot(&self) -> Option<&PlacementSnapshot> {
        self.find_held_placement_preview()?
            .find_placement_snapshot()
    }

    /// Hold the session's answer to placement mode's selected target in the
    /// held available preview ([`Self::find_held_placement_preview`]), built
    /// with [`PlacementSnapshot::build_placed_preview`] only when the preview
    /// or the target differs from the answer held. With no available held
    /// preview or no target, no answer is held.
    pub(crate) fn update_placement_target_outcome(&mut self) {
        let held_placement_snapshot =
            self.find_held_placement_preview()
                .and_then(|held_placement_preview| {
                    held_placement_preview
                        .find_placement_snapshot()
                        .map(|placement_snapshot| (held_placement_preview, placement_snapshot))
                });
        let (Some((held_placement_preview, placement_snapshot)), Some(placement_target)) =
            (held_placement_snapshot, self.get_placement_target())
        else {
            self.placement_state.placement_target_outcome = None;
            return;
        };
        let is_outcome_current = self
            .placement_state
            .placement_target_outcome
            .as_ref()
            .is_some_and(|placement_target_outcome| {
                placement_target_outcome.placement_preview == *held_placement_preview
                    && placement_target_outcome.placement_target == *placement_target
            });
        if is_outcome_current {
            return;
        }
        let placement_target_outcome = PlacementTargetOutcome {
            placement_preview: Arc::clone(held_placement_preview),
            placement_target: placement_target.clone(),
            placed_preview: placement_snapshot.build_placed_preview(placement_target),
        };
        self.placement_state.placement_target_outcome = Some(placement_target_outcome);
    }

    /// The answer [`Self::update_placement_target_outcome`] last built.
    #[must_use]
    pub(crate) fn get_placement_target_outcome(&self) -> Option<&PlacementTargetOutcome> {
        self.placement_state.placement_target_outcome.as_ref()
    }

    /// The session's refusal of the selected target in the answer
    /// [`Self::update_placement_target_outcome`] last built. `None` with no
    /// answer, and for a target the session accepts.
    #[must_use]
    pub(crate) fn find_placement_refusal(&self) -> Option<&PlacementPreviewError> {
        self.get_placement_target_outcome()
            .and_then(|placement_target_outcome| {
                placement_target_outcome.placed_preview.as_ref().err()
            })
    }

    /// The settings this viewer owns.
    #[must_use]
    pub fn get_client_config(&self) -> &ClientConfig {
        &self.client_config
    }

    /// The folder this viewer saves received files in: `download-folder`, else
    /// the download folder of the OS
    /// ([`koshi_paths::resolve_download_directory`]). `None` when neither is
    /// set.
    #[must_use]
    pub(crate) fn find_download_directory(&self) -> Option<std::path::PathBuf> {
        self.client_config
            .file_transfer
            .download_directory
            .clone()
            .or_else(koshi_paths::resolve_download_directory)
    }

    /// Record that the viewer shares `variable_name` with the remote server
    /// named `server_reference`: add it to that server's `share_sockets` when
    /// missing, and add a server block with default actions when absent.
    pub(crate) fn record_shared_viewer_socket(
        &mut self,
        server_reference: &str,
        variable_name: &str,
    ) {
        let share_sockets = &mut self
            .find_or_add_remote_server_config(server_reference)
            .share_sockets;
        if !share_sockets.iter().any(|shared| shared == variable_name) {
            share_sockets.push(variable_name.to_string());
        }
    }

    /// Record that a forward from a pane of the remote server named
    /// `server_reference` may connect to `forward_target` with no question: add
    /// it to that server's `allowed_forward_targets` when missing, and add a
    /// server block with default actions when absent.
    pub(crate) fn record_allowed_forward_target(
        &mut self,
        server_reference: &str,
        forward_target: &str,
    ) {
        let allowed_forward_targets = &mut self
            .find_or_add_remote_server_config(server_reference)
            .allowed_forward_targets;
        if !allowed_forward_targets
            .iter()
            .any(|allowed| allowed == forward_target)
        {
            allowed_forward_targets.push(forward_target.to_string());
        }
    }

    /// The running settings of the remote server named `server_reference`,
    /// added with default values when no block names it.
    fn find_or_add_remote_server_config(
        &mut self,
        server_reference: &str,
    ) -> &mut RemoteServerConfig {
        let remote_servers = &mut self.client_config.remote_servers;
        let server_index = remote_servers
            .iter()
            .position(|remote_server| remote_server.server_reference == server_reference)
            .unwrap_or_else(|| {
                remote_servers.push(RemoteServerConfig::default_for_reference(server_reference));
                remote_servers.len() - 1
            });
        &mut remote_servers[server_index]
    }

    /// The chrome colors every koshi-owned surface in this client's frames is
    /// painted with.
    #[must_use]
    pub fn get_theme(&self) -> &Theme {
        &self.theme
    }

    /// Set the corners of every box in this client's frames. A config reload
    /// keeps them.
    pub fn set_border_glyph_set(&mut self, border_glyph_set: BorderGlyphSet) {
        self.theme.border_glyph_set = border_glyph_set;
    }

    /// Draw this client's frames in the colors a terminal of `color_depth`
    /// shows ([`Theme::reduce_colors`]). A config reload keeps them. Call it
    /// once, before the first frame.
    pub fn set_color_depth(&mut self, color_depth: ColorDepth) {
        self.theme.reduce_colors(color_depth);
    }

    /// Whether this viewer grabs the mouse for text selection, as the session
    /// last reported it.
    #[must_use]
    pub fn is_mouse_selection_enabled(&self) -> bool {
        self.is_mouse_selection_enabled
    }

    /// Set whether this viewer grabs the mouse for text selection.
    ///
    /// Called when the session reports the mode for this viewer, either as an
    /// event or in the frame an attached viewer reads. The session owns the
    /// mode; this only moves the viewer's copy of it, which mouse routing
    /// reads. A change ends pane placement mode, the move chooser, floating
    /// pane move mode that waits for no move, and the floating pane tray.
    pub fn set_mouse_selection_enabled(&mut self, is_mouse_selection_enabled: bool) {
        if self.is_mouse_selection_enabled != is_mouse_selection_enabled {
            if self.is_placement_mode_active() {
                self.cancel_placement_mode();
            }
            self.close_pane_move_mode();
            self.close_floating_pane_tray();
        }
        self.is_mouse_selection_enabled = is_mouse_selection_enabled;
    }
}

/// Whether the pane `client_snapshot` focuses is floating: one of
/// `session_snapshot`'s
/// [`floating_panes`](SessionSnapshot::floating_panes). `false` when the
/// client focuses no pane.
pub(crate) fn is_focused_pane_floating(
    session_snapshot: &SessionSnapshot,
    client_snapshot: &ClientSnapshot,
) -> bool {
    client_snapshot
        .focused_pane_id
        .is_some_and(|focused_pane_id| session_snapshot.is_floating_pane(focused_pane_id))
}
