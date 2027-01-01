//! Canonical event vocabulary.
//!
//! [`Event`] and its nested enums are the single source of truth for every
//! completed fact the runtime emits. Like [`crate::command`], these are pure
//! data shells: no handlers, no behaviour, no runtime state. Emission,
//! delivery, backpressure, and privacy gating all live in higher layers; this
//! module only names *what* has happened.
//!
//! Events are append-only facts; none requests a mutation. Every variant and
//! payload holds only serde-friendly types that mean the same thing in another
//! process (IPC watchers, storage). Timestamps are `SystemTime`, never
//! `Instant`. No raw OS handles and no `&mut` references.

use std::num::NonZeroU32;
use std::time::SystemTime;

use crate::action::ActionReference;
use crate::attention::AttentionReason;
use crate::command::PanePlacementTarget;
use crate::geometry::{PaneArea, Point, Size};
use crate::ids::{ClientId, CommandId, PaneId, SessionId, SubscriberId, TabId};
use crate::lock::LockMode;
use crate::process::PtySize;
use crate::selection::Selection;
use serde::{Deserialize, Serialize};

/// A completed fact emitted by the runtime.
///
/// Variants are grouped to match the sections further down the file: pane/tab
/// lifecycle, input modes, shell integration, pane attention, selection,
/// floating pane views, and session lifecycle. Each variant wraps a like-named
/// payload struct. `Quit` wraps its [`QuitCause`]; `Restarting` carries
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    // Pane and tab lifecycle.
    /// A pane was created and registered.
    PaneCreated(PaneCreated),
    /// A pane's child process exited.
    PaneProcessExited(PaneProcessExited),
    /// A pane's close transaction started.
    PaneClosing(PaneClosing),
    /// A pane left the registry, and its tab's layout or the floating set.
    PaneRemoved(PaneRemoved),
    /// Focus moved to a pane.
    PaneFocused(PaneFocused),
    /// A pane's PTY was resized (emitted per affected pane after a layout solve).
    PtyResized(PtyResized),
    /// A tab's layout tree, or one client's zoom or shown stack member in it,
    /// changed.
    LayoutChanged(LayoutChanged),
    /// A floating pane's layout tree, or one client's zoom or shown stack
    /// member in it, changed.
    FloatingPaneLayoutChanged(FloatingPaneLayoutChanged),
    /// A checked pane placement committed in the session.
    PanePlacementCommitted(PanePlacementCommitted),
    /// A tab was created.
    TabCreated(TabCreated),
    /// A tab was closed.
    TabClosed(TabClosed),
    /// Focus moved to a tab.
    TabFocused(TabFocused),
    /// A tab moved to a new index.
    TabMoved(TabMoved),
    /// A client has no visible pane: every pane in its tab is suppressed.
    TerminalTooSmallEntered(TerminalTooSmallEntered),
    /// Configuration reload succeeded and was atomically swapped in.
    ConfigReloaded(ConfigReloaded),

    // Input modes.
    /// The active input mode changed (normal or locked).
    InputModeChanged(InputModeChanged),
    /// A client's mouse-select mode was turned on or off.
    MouseSelectChanged(MouseSelectChanged),

    // Shell integration (OSC 133 semantic prompts).
    /// A command began running in a pane (OSC 133;C). Carries no command text.
    PaneCommandStarted(PaneCommandStarted),
    /// A command finished in a pane (OSC 133;D). Carries no command text and
    /// no exit code.
    PaneCommandFinished(PaneCommandFinished),

    // Pane attention.
    /// A pane began to wait for a person, or the reason it waits changed.
    PaneAttentionRaised(PaneAttentionRaised),
    /// A pane stopped waiting for a person.
    PaneAttentionCleared(PaneAttentionCleared),

    // Selection.
    /// The active selection changed or was cleared. A selection appearing
    /// enters visual mode; a selection clearing leaves it. No other event
    /// reports entering or leaving visual mode.
    SelectionChanged(SelectionChanged),

    // Floating pane views.
    /// A client stored a new top-left cell for a floating pane in its own
    /// view.
    FloatingPaneMoved(FloatingPaneMoved),
    /// A client pinned or unpinned a floating pane in its own view.
    FloatingPanePinChanged(FloatingPanePinChanged),
    /// A client minimized or restored a floating pane in its own view.
    FloatingPaneMinimizedChanged(FloatingPaneMinimizedChanged),

    // Session lifecycle.
    /// The session is over. The payload names what ended it: a quit request,
    /// or the last tab closing, with the child exit that emptied it when one
    /// did. A terminal event — nothing follows it.
    Quit(QuitCause),
    /// The session server is replacing its own process image with the binary
    /// now on disk. The session, its panes and their child processes stay as
    /// they are; only the process running them changes. A terminal event —
    /// nothing follows it.
    Restarting,
}

impl Event {
    /// The variant's name, e.g. `"PaneCreated"`. Contains nothing from the
    /// payload, including user text.
    #[must_use]
    pub fn get_event_name(&self) -> &'static str {
        match self {
            Event::PaneCreated(_) => "PaneCreated",
            Event::PaneProcessExited(_) => "PaneProcessExited",
            Event::PaneClosing(_) => "PaneClosing",
            Event::PaneRemoved(_) => "PaneRemoved",
            Event::PaneFocused(_) => "PaneFocused",
            Event::PtyResized(_) => "PtyResized",
            Event::LayoutChanged(_) => "LayoutChanged",
            Event::FloatingPaneLayoutChanged(_) => "FloatingPaneLayoutChanged",
            Event::PanePlacementCommitted(_) => "PanePlacementCommitted",
            Event::TabCreated(_) => "TabCreated",
            Event::TabClosed(_) => "TabClosed",
            Event::TabFocused(_) => "TabFocused",
            Event::TabMoved(_) => "TabMoved",
            Event::TerminalTooSmallEntered(_) => "TerminalTooSmallEntered",
            Event::ConfigReloaded(_) => "ConfigReloaded",
            Event::InputModeChanged(_) => "InputModeChanged",
            Event::MouseSelectChanged(_) => "MouseSelectChanged",
            Event::PaneCommandStarted(_) => "PaneCommandStarted",
            Event::PaneCommandFinished(_) => "PaneCommandFinished",
            Event::PaneAttentionRaised(_) => "PaneAttentionRaised",
            Event::PaneAttentionCleared(_) => "PaneAttentionCleared",
            Event::SelectionChanged(_) => "SelectionChanged",
            Event::FloatingPaneMoved(_) => "FloatingPaneMoved",
            Event::FloatingPanePinChanged(_) => "FloatingPanePinChanged",
            Event::FloatingPaneMinimizedChanged(_) => "FloatingPaneMinimizedChanged",
            Event::Quit(_) => "Quit",
            Event::Restarting => "Restarting",
        }
    }
}

// ============================================================================
// Session lifecycle
// ============================================================================

/// Payload for [`Event::Quit`]: what ended the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuitCause {
    /// A quit was asked for: `kill-session`, the last client leaving under
    /// `auto-close-session`, or the session process being told to stop.
    Requested,
    /// The session's last tab closed.
    LastTabClosed {
        /// The tab that closed.
        tab_id: TabId,
        /// The child exit that emptied the tab, when a process exit started
        /// the close. `None` when a command closed the pane or the tab.
        pane_exit: Option<PaneProcessExited>,
    },
}

// ============================================================================
// Pane and tab lifecycle
// ============================================================================

/// Payload for [`Event::PaneCreated`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCreated {
    /// The new pane.
    pub pane_id: PaneId,
    /// The tab it belongs to; `None` when the pane floats. A message without
    /// `tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tab_id: Option<TabId>,
}

/// Payload for [`Event::PaneProcessExited`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcessExited {
    /// The pane whose process exited.
    pub pane_id: PaneId,
    /// The process exit code; `None` when a signal terminated the process.
    pub exit_code: Option<i32>,
    /// The signal number that terminated the process; `None` when the process
    /// exited with a code. Exactly one of `exit_code` and `signal` is `Some`.
    /// Always `None` on Windows. `Some(0)` is a signal whose number the
    /// platform did not report.
    pub signal: Option<i32>,
}

impl PaneProcessExited {
    /// `true` unless the process exited with code `0` and no signal: a non-zero
    /// code, any present `signal`, and an unobserved exit (`exit_code:
    /// Some(-1)`) are all failures. A value carrying both `exit_code: Some(0)`
    /// and a `signal` is a failure.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        self.signal.is_some() || self.exit_code != Some(0)
    }
}

/// Payload for [`Event::PaneClosing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneClosing {
    /// The pane whose close transaction started.
    pub pane_id: PaneId,
}

/// Payload for [`Event::PaneRemoved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRemoved {
    /// The pane removed from the registry, and from its tab's layout or the
    /// session's floating set.
    pub pane_id: PaneId,
    /// The tab it was removed from; `None` when the pane floated. A message
    /// without `tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tab_id: Option<TabId>,
}

/// Payload for [`Event::PaneFocused`].
///
/// `tab_id: Some(tab)` reports a new focused pane of that tab for the client.
/// `tab_id: None` reports that the client's input moved to the floating pane
/// `pane_id`. When the client's input leaves its floating panes, one event
/// names the client's active tab and the pane it focused there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneFocused {
    /// The client whose focus moved.
    pub client_id: ClientId,
    /// The tab the focus moved in; `None` when the newly focused pane floats.
    /// A message without `tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tab_id: Option<TabId>,
    /// The newly focused pane.
    pub pane_id: PaneId,
    /// When the client's input moves into, out of or between floating panes,
    /// the pane that held the input before. Otherwise, the pane the client
    /// focused in the tab before, if any. Tab `db` focuses `vim`, then
    /// `core:focus-next-floating-pane` onto float `htop` gives
    /// `previous_pane_id: vim`, and a directional focus back gives
    /// `previous_pane_id: htop`.
    pub previous_pane_id: Option<PaneId>,
}

/// Payload for [`Event::PtyResized`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyResized {
    /// The pane whose PTY was resized.
    pub pane_id: PaneId,
    /// The new PTY dimensions in cells.
    pub pty_size: PtySize,
}

/// Payload for [`Event::LayoutChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutChanged {
    /// The tab whose layout tree, or one client's view of it, changed.
    pub tab_id: TabId,
}

/// Payload for [`Event::FloatingPaneLayoutChanged`].
///
/// A split inside floating pane `[htop]` gives `pane_ids: [htop, zsh]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingPaneLayoutChanged {
    /// Every pane of the floating pane after the change, in layout order.
    pub pane_ids: Vec<PaneId>,
}

/// Payload for [`Event::PanePlacementCommitted`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanePlacementCommitted {
    /// The command whose transaction committed this placement.
    pub command_id: CommandId,
    /// The panes the placement takes from their source: the source pane
    /// alone, or every pane of a floating pane that docks whole, in layout
    /// order. A swap names its source pane and not the pane it exchanges
    /// with.
    pub source_pane_ids: Vec<PaneId>,
    /// The tab that owned the panes before the placement; `None` when they
    /// floated. A message without `source_tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub source_tab_id: Option<TabId>,
    /// The tab that owns the panes after the placement; `None` when they
    /// float. A message without `destination_tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub destination_tab_id: Option<TabId>,
    /// The checked swap, insertion or undock target used by the committed
    /// transaction.
    pub placement_target: PanePlacementTarget,
}

/// The last committed pane placement that named one tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastPanePlacement {
    /// The command whose transaction committed the placement.
    pub command_id: CommandId,
    /// The panes the placement took from their source
    /// ([`PanePlacementCommitted::source_pane_ids`]).
    pub source_pane_ids: Vec<PaneId>,
}

/// Payload for [`Event::TabCreated`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabCreated {
    /// The new tab.
    pub tab_id: TabId,
}

/// Payload for [`Event::TabClosed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabClosed {
    /// The closed tab.
    pub tab_id: TabId,
}

/// Payload for [`Event::TabFocused`].
///
/// The active tab is per-client state; `client_id` names the client whose
/// view switched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabFocused {
    /// The client whose active tab changed.
    pub client_id: ClientId,
    /// The newly focused tab.
    pub tab_id: TabId,
    /// The tab the client was viewing before the switch. When the switch was
    /// forced by a tab close, this is the closed tab.
    pub previous_tab_id: TabId,
}

/// Payload for [`Event::TabMoved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMoved {
    /// The moved tab.
    pub tab_id: TabId,
    /// The tab's previous zero-based index.
    pub previous_tab_index: usize,
    /// The tab's new zero-based index.
    pub new_tab_index: usize,
}

/// Why a client has no visible pane area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalTooSmallCause {
    /// The client's viewport cannot fit the built-in chrome and pane minimum.
    Terminal,
    /// The client's own edge regions leave no pane area.
    Regions,
}

/// Payload for [`Event::TerminalTooSmallEntered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTooSmallEntered {
    /// The affected client.
    pub client_id: ClientId,
    /// The viewport size that could not fit any pane.
    pub viewport_size: Size,
    /// The pane area the client reported, or `None` when it reported no area.
    pub pane_area: Option<PaneArea>,
    /// The reason the client has no visible pane area.
    pub cause: TerminalTooSmallCause,
}

/// Payload for [`Event::ConfigReloaded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigReloaded {
    /// The session whose config was reloaded.
    pub session_id: SessionId,
}

// ============================================================================
// Input modes
// ============================================================================

/// Payload for [`Event::InputModeChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputModeChanged {
    /// The client whose input mode changed. Lock mode is client-scoped:
    /// clients sharing a session hold independent modes.
    pub client_id: ClientId,
    /// The mode now in effect.
    ///
    /// Visual mode is not one of these: a highlight changes nothing about how a
    /// key is interpreted. A key bound to a koshi shortcut still fires it; a key
    /// that reaches the pane's program clears that pane's highlight on the way.
    /// The highlight itself is reported by [`Event::SelectionChanged`].
    pub lock_mode: LockMode,
}

/// Payload for [`Event::MouseSelectChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseSelectChanged {
    /// The client whose mouse-select mode changed. Mouse select is
    /// client-scoped: clients sharing a session hold independent modes.
    pub client_id: ClientId,
    /// Whether the client now grabs the mouse for text selection.
    pub is_enabled: bool,
}

// ============================================================================
// Shell integration (OSC 133 semantic prompts)
// ============================================================================

/// Payload for [`Event::PaneCommandStarted`].
///
/// Emitted when a shell reports that a command started, via OSC 133;C — a
/// terminal escape sequence shells emit around each command for prompt
/// integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCommandStarted {
    /// The pane whose shell reported a command starting.
    pub pane_id: PaneId,
}

/// Payload for [`Event::PaneCommandFinished`].
///
/// Emitted when a shell reports that a command finished, via OSC 133;D.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCommandFinished {
    /// The pane whose shell reported the command ending.
    pub pane_id: PaneId,
}

// ============================================================================
// Pane attention
// ============================================================================

/// Payload for [`Event::PaneAttentionRaised`].
///
/// Emitted when a pane that waits for nobody starts to wait, and when a
/// signal gives a waiting pane another reason. A signal with the reason the
/// pane already holds emits nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAttentionRaised {
    /// The pane that waits.
    pub pane_id: PaneId,
    /// The tab that holds the pane; `None` when the pane floats. A message
    /// without `tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tab_id: Option<TabId>,
    /// What the program sent most recently.
    pub reason: AttentionReason,
    /// The read time of the first signal since the pane last stopped waiting.
    pub raised_at: SystemTime,
}

/// Payload for [`Event::PaneAttentionCleared`].
///
/// Emitted once when a waiting pane stops waiting: a client attended it, or
/// its program withdrew the OSC 99 notification that set the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAttentionCleared {
    /// The pane that stopped waiting.
    pub pane_id: PaneId,
    /// The tab that holds the pane; `None` when the pane floats. A message
    /// without `tab_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tab_id: Option<TabId>,
    /// The client that attended the pane. `None` when the program withdrew
    /// its notification (`OSC 99 ; i=<id> : p=close`). A message without
    /// `client_id` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub client_id: Option<ClientId>,
}

// ============================================================================
// Delivery and rejection reasons
// ============================================================================

/// A subscriber's report of the deliveries it missed while its queue was full,
/// carried by the snapshot that returns it to live delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriberLagged {
    /// The subscriber whose queue overflowed.
    pub subscriber_id: SubscriberId,
    /// How many deliveries were dropped.
    pub dropped_event_count: u64,
}

/// Why a command was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    /// The resolved target disappeared before the mutation applied.
    TargetGone,
    /// The target matched more than one entity, and none is picked. The help
    /// of the rejection says how to name one.
    TargetAmbiguous,
    /// An explicit target matched nothing.
    TargetNotFound,
    /// A client-scoped command's source client detached.
    SourceClientStale,
    /// A capability or authorization check failed.
    Unauthorized,
    /// The command is invalid in the current state.
    InvalidState,
    /// A resize would drop a pane below its minimum size.
    MinimumSize,
    /// A command that acts on an attached client found no client attached to
    /// the session.
    NoClientAttached,
    /// A key binding fired against a frame older than the last move of the
    /// client's input to another pane that the client's own connection did
    /// not make. Examples: another client closed that pane, the CLI moved the
    /// client's focus, or the pane's program exited. On a new connection, the
    /// move counts when the pane the client's screen showed no longer takes
    /// its input.
    ViewChanged,
}

/// The help text of a [`RejectReason::TargetAmbiguous`] refusal of a command that acts for one client
/// when several are attached and the command named none.
pub const SEVERAL_CLIENTS_ATTACHED_HELP: &str = "several clients are attached";

impl std::fmt::Display for RejectReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RejectReason::TargetGone => formatter.write_str("target no longer exists"),
            RejectReason::TargetAmbiguous => formatter.write_str("target matched more than one"),
            RejectReason::TargetNotFound => formatter.write_str("no target matched"),
            RejectReason::SourceClientStale => formatter.write_str("source client has detached"),
            RejectReason::Unauthorized => formatter.write_str("command not permitted"),
            RejectReason::InvalidState => formatter.write_str("invalid in the current state"),
            RejectReason::MinimumSize => formatter.write_str("below minimum size"),
            RejectReason::NoClientAttached => {
                formatter.write_str("no client is attached to the session")
            }
            RejectReason::ViewChanged => formatter.write_str("your view changed as you typed"),
        }
    }
}

/// One run of equal command rejections that a session held for a client
/// whose queue was full: the action the client's key fired, the reason, the
/// session's hint, and how many rejections in a row carried them.
///
/// Example: three `core:resize-pane-left` rejections with
/// [`RejectReason::MinimumSize`] and no hint make one run with
/// `repeat_count` 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldCommandRejection {
    /// The action the client's key fired, or `None` when no key fired the
    /// commands. A run without `fired_action` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub fired_action: Option<ActionReference>,
    /// Why the session rejected the commands.
    pub reject_reason: RejectReason,
    /// The session's hint for resolving the rejection, or `None`. A run
    /// without `help` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub help: Option<String>,
    /// How many rejections in a row the run holds, from 1. Saturates at
    /// [`u32::MAX`].
    pub repeat_count: NonZeroU32,
}

/// A tab, pane, or client that a command names by its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMemberId {
    /// A tab of the session.
    Tab(TabId),
    /// A tiled or floating pane of the session.
    Pane(PaneId),
    /// A client attached to the session.
    Client(ClientId),
}

/// The help a [`RejectReason::TargetNotFound`] carries when `member_id` names
/// no member of the session `session_name`.
///
/// For session `work`: ``tab tab-<uuid> is not in session `work` ``,
/// ``pane pane-<uuid> is not in session `work` ``, and
/// ``client client-<uuid> is not attached to session `work` ``.
#[must_use]
pub fn format_member_not_in_session_help(member_id: SessionMemberId, session_name: &str) -> String {
    match member_id {
        SessionMemberId::Tab(tab_id) => format!("tab {tab_id} is not in session `{session_name}`"),
        SessionMemberId::Pane(pane_id) => {
            format!("pane {pane_id} is not in session `{session_name}`")
        }
        SessionMemberId::Client(client_id) => {
            format!("client {client_id} is not attached to session `{session_name}`")
        }
    }
}

// ============================================================================
// Selection and copy
// ============================================================================

/// Payload for [`Event::SelectionChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionChanged {
    /// The client whose selection changed. A selection belongs to one client:
    /// two clients viewing the same pane select independently.
    pub client_id: ClientId,
    /// The pane the selection is in.
    pub pane_id: PaneId,
    /// The current selection, or `None` when cleared.
    pub selection: Option<Selection>,
}

// ============================================================================
// Floating pane views
// ============================================================================

/// Payload for [`Event::FloatingPaneMoved`].
///
/// A floating pane's position is per-client state: `client_id` names the
/// client whose view changed. Every other client's view of the floating pane
/// stays as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingPaneMoved {
    /// The client whose view of the floating pane moved.
    pub client_id: ClientId,
    /// Every pane of the floating pane that moved, in layout order.
    pub pane_ids: Vec<PaneId>,
    /// The floating pane's stored top-left cell, counted from the client's
    /// pane-area origin, exactly as the command named it.
    pub top_left_cell: Point,
}

/// Payload for [`Event::FloatingPanePinChanged`].
///
/// A pin is per-client state: `client_id` names the client whose view
/// changed. Every other client's view of the floating pane stays as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingPanePinChanged {
    /// The client that pinned or unpinned the floating pane.
    pub client_id: ClientId,
    /// Every pane of the floating pane whose pin changed, in layout order.
    pub pane_ids: Vec<PaneId>,
    /// Whether the client now has the floating pane pinned.
    pub is_pinned: bool,
}

/// Payload for [`Event::FloatingPaneMinimizedChanged`].
///
/// Minimizing is per-client state: `client_id` names the client whose view
/// changed. Every other client's view of the floating pane stays as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingPaneMinimizedChanged {
    /// The client that minimized or restored the floating pane.
    pub client_id: ClientId,
    /// Every pane of the floating pane whose minimized state changed, in
    /// layout order.
    pub pane_ids: Vec<PaneId>,
    /// Whether the client now has the floating pane minimized.
    pub is_minimized: bool,
}

#[cfg(test)]
pub(crate) mod tests;
