//! Command dispatch: the single entrypoint every requested mutation passes
//! through.
//!
//! `Server::dispatch` — reached from outside the crate through
//! [`Server::submit_command`] — validates one [`CommandEnvelope`] against live
//! state, then routes it via an exhaustive `match` on [`Command`] — one arm per
//! variant. Validation runs first: a command whose command source may not issue it, or
//! whose target does not resolve, is rejected before any handler runs. The
//! match is exhaustive, so every `Command` variant has an arm here.
//!
//! This file holds the dispatch table, target resolution types, the helpers
//! every handler shares, and the handlers for the commands that end a session
//! or leave one — quit, detach, detach-all, and the switch that moves one
//! client to another session. The rest live in submodules by what they act on:
//! `pane`, `tab`, `client`, `visual`, with target resolution in `resolve`.
//! `client_action` asks one attached client to run a viewer-local action that
//! `koshi actions run` named, and answers the caller. `forward_start` asks
//! the receiving terminal of a pane to start one forward, and answers the
//! caller.

use std::collections::{BTreeMap, HashMap};
use std::num::{NonZeroU16, NonZeroU64};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::SystemTime;

use crate::runtime::{
    spawn_env::{add_koshi_environment, add_viewer_socket_environment},
    transaction::TransactionScope,
};
use crate::server::Server;
use koshi_core::notification::NotificationSeverity;
use koshi_core::{
    action::ActionReference,
    command::{
        ClearSelectionArgs, CloseFloatingPaneArgs, ClosePaneArgs, CloseTabArgs, Command,
        CommandEnvelope, CommandResult, CommandSource, CopyArgs, DetachArgs, DockDestination,
        DockFloatingPaneArgs, FocusPaneArgs, FocusTabArgs, FocusTarget, LockModeArgs,
        MoveFloatingPaneArgs, MovePaneArgs, MoveTabArgs, NewPaneArgs, NewPanePlacement, NewTabArgs,
        PanePlacementAnchor, PanePlacementTarget, PlacePaneArgs, QuitArgs, ResizePaneArgs,
        ScrollPaneArgs, Selection, SelectionKind, SetSelectionArgs, SwitchSessionArgs,
        SwitchTarget, TabTarget, TiledPlacementTarget, ToggleLockModeArgs, VisualCommand,
        WriteToPaneArgs,
    },
    command_target::TabReference,
    constant::GRACEFUL_TIMEOUT_DURATION,
    event::{
        Event, FloatingPaneLayoutChanged, FloatingPaneMoved, FloatingPanePinChanged,
        InputModeChanged, LastPanePlacement, LayoutChanged, MouseSelectChanged,
        PanePlacementCommitted, PaneProcessExited, PtyResized, RejectReason, SelectionChanged,
        TabFocused,
    },
    geometry::{
        Direction, FloatingPaneDimension, FloatingPanePosition, FloatingPaneSize, PaneArea,
        PixelCellSize, Point, Rect, Size, DEFAULT_FLOATING_PANE_SIZE,
    },
    ids::{ClientId, CommandId, FloatingPaneId, LayoutAreaId, PaneId, SessionId, TabId},
    lock::LockMode,
    naming::{generate_name, NameKind},
    process::{ExitStatus, KillPolicy, PtySize, SpawnSpec},
};
use koshi_layout::{
    content::{find_content_rect, list_content_rects},
    edit::{add_panes_to_stack, split_leaf},
    mode::LayoutMode,
    neighbor::select_directional_neighbor,
    placement::{
        place_docking_tree_in_tab, place_pane_within_tree, solve_placed_tab, PlacedTabLayout,
        PlacementError, PlacementTarget,
    },
    resize::{resize_layout_with_sizing, ResizeError},
    solver::{
        is_layout_within_rect, solve_layout_with_mode, solve_layout_with_sizing, LayoutSolve,
        PaneSizing,
    },
    tree::LayoutNode,
};
use koshi_pty::backend::state::{PtyBackend, UNOBSERVED_EXIT};
use koshi_pty::resize::{compute_pty_size, resize_for_layout_change};
use koshi_session::client::{
    compute_floating_pane_size_cap, place_floating_pane, Client, ClientOrigin, FloatingPaneView,
    SmallestViewerSize,
};
use koshi_session::error::FloatingSetError;
use koshi_session::session::{
    cascade::{
        apply_child_exit, remove_floating_pane, remove_pane_cascade, remove_pane_from_floating_pane,
    },
    focus::{
        apply_floating_pane_focus, apply_tiled_pane_focus,
        build_floating_pane_minimized_changed_events, build_pane_focused_event,
        update_client_tab_focus,
    },
    lifecycle::SessionLifecycle,
    pane_ops::{self, NewPaneSpec},
    placement::{
        commit_cross_tab_placement, commit_dock_placement, commit_undock_placement,
        compute_placement_tab_sizes, compute_tab_size_after_clients_move,
        find_lifted_floating_pane_rect, find_nearest_dock_target,
        find_nearest_floating_pane_dock_target, list_moving_client_ids, DockSource,
        PlacementCommitError,
    },
    state::{compute_one_pane_floating_content_size, FloatingPane, Session},
    tab_ops,
};

/// The help of the [`RejectReason::InvalidState`] of a command on a tab that
/// no attached client contributes a pane area to.
const TAB_NOT_VIEWED_HELP: &str = "pane's tab is not viewed by any client";

/// The `previous_tab_id` of each [`Event::TabFocused`] in `emitted_events`:
/// every tab a client switched away from, each tab once, in event order.
fn list_tab_ids_switched_away_from(emitted_events: &[Event]) -> Vec<TabId> {
    let mut switched_away_tab_ids = Vec::new();
    for emitted_event in emitted_events {
        if let Event::TabFocused(tab_focused) = emitted_event {
            if !switched_away_tab_ids.contains(&tab_focused.previous_tab_id) {
                switched_away_tab_ids.push(tab_focused.previous_tab_id);
            }
        }
    }
    switched_away_tab_ids
}

/// How a closed pane's child dies: an immediate force-kill when
/// `should_force_close` is set, else a graceful close that escalates after
/// [`GRACEFUL_TIMEOUT_DURATION`]. `should_kill_process_tree` widens the picked
/// kill to the child's whole process group.
fn compute_pane_kill_policy(
    should_force_close: bool,
    should_kill_process_tree: bool,
) -> KillPolicy {
    let kill_policy = if should_force_close {
        KillPolicy::Force
    } else {
        KillPolicy::Graceful {
            timeout_duration: GRACEFUL_TIMEOUT_DURATION,
        }
    };
    if should_kill_process_tree {
        kill_policy.apply_tree_scope()
    } else {
        kill_policy
    }
}

/// A generated tab name that no tab of `session` holds: [`generate_name`] for
/// [`NameKind::Tab`], with each tab's name counted as taken. Each call starts
/// its walk at a random name: two calls on the same session can return
/// different names.
pub(crate) fn generate_tab_name(session: &Session) -> String {
    generate_name(NameKind::Tab, |candidate_tab_name| {
        session
            .tabs
            .values()
            .any(|tab| tab.get_tab_name() == candidate_tab_name)
    })
}

/// One viewer of a tab or of a floating pane: whether it can pan, and each
/// pane's content rect as it draws it, `None` for a pane it draws no content
/// for.
type ViewerContentRects = (bool, Vec<(PaneId, Option<Rect>)>);

/// The PTY size for a tab's sole root pane filling `tab_size`: solve the
/// single-pane layout, take the root's content rect, and clamp it to a PTY size.
/// Shared by the new-tab path and genesis.
///
/// A pane the solve gives no content rect falls back to the whole `tab_size`
/// rect.
pub(crate) fn compute_root_pane_pty_size(
    pane_id: PaneId,
    tab_size: Size,
    pane_sizing: PaneSizing,
) -> PtySize {
    let tab_layout_rect = Rect::from_size_at_origin(tab_size);
    let root_layout_solve =
        solve_layout_with_sizing(&LayoutNode::Pane(pane_id), tab_layout_rect, pane_sizing);
    let pane_content_rect =
        find_content_rect(&root_layout_solve, pane_id).unwrap_or(tab_layout_rect);
    compute_pty_size(pane_content_rect)
}

/// The PTY size for every pane in `layout_tree` filling `tab_size`: solve the whole
/// tree once, then clamp each pane's content rect to a PTY size, in layout
/// order. A multi-pane tab's panes each spawn at their tiled slice this way,
/// not the whole tab. A pane the solve suppressed for lack of space has no
/// content rect and falls back to the full tab rect — the same floor
/// [`compute_root_pane_pty_size`] uses.
pub(crate) fn compute_pane_spawn_sizes(
    layout_tree: &LayoutNode,
    tab_size: Size,
    pane_sizing: PaneSizing,
) -> Vec<(PaneId, PtySize)> {
    let tab_layout_rect = Rect::from_size_at_origin(tab_size);
    list_content_rects(&solve_layout_with_sizing(
        layout_tree,
        tab_layout_rect,
        pane_sizing,
    ))
    .into_iter()
    .map(|(pane_id, content_rect)| {
        (
            pane_id,
            compute_pty_size(content_rect.unwrap_or(tab_layout_rect)),
        )
    })
    .collect()
}

/// The tab named by the first [`Event::TabFocused`] in `emitted_events`, or
/// `None` when `emitted_events` holds none.
fn find_first_focused_tab_id(emitted_events: &[Event]) -> Option<TabId> {
    emitted_events.iter().find_map(|event| match event {
        Event::TabFocused(focused_tab) => Some(focused_tab.tab_id),
        _ => None,
    })
}

/// A validation failure: the reason a command was rejected, plus an optional
/// human-facing hint. The `Err` half of [`Server::validate_command`].
struct Rejection {
    reason: RejectReason,
    help: Option<String>,
    /// `false` only for a border that cannot move one cell
    /// ([`Rejection::from_unmovable_border`]); [`Server::reject_command`]
    /// logs every other rejection.
    should_log: bool,
}

impl Rejection {
    /// A rejection with the given reason and a hint string.
    fn from_reason_and_help(reason: RejectReason, help: &str) -> Self {
        Rejection {
            reason,
            help: Some(help.to_string()),
            should_log: true,
        }
    }

    /// A rejection with the given reason and no hint.
    fn from_reason(reason: RejectReason) -> Self {
        Rejection {
            reason,
            help: None,
            should_log: true,
        }
    }

    /// A rejection with `reason` and the hint `help`, for a border that
    /// cannot move one cell: [`RejectReason::MinimumSize`] when a pane is at
    /// its minimum size, [`RejectReason::InvalidState`] when the layout holds
    /// the border in place. It is not logged.
    fn from_unmovable_border(reason: RejectReason, help: String) -> Self {
        Rejection {
            reason,
            help: Some(help),
            should_log: false,
        }
    }
}

/// The name of the `direction` side of a pane or a pane area: `left`,
/// `right`, `top` or `bottom`. `Direction::Up` gives `top`.
fn format_side_name(direction: Direction) -> &'static str {
    match direction {
        Direction::Left => "left",
        Direction::Right => "right",
        Direction::Up => "top",
        Direction::Down => "bottom",
    }
}

/// The resolved concrete target of a [`Command::NewPane`] with a split or a
/// stacked placement: the session and the layout tree the new pane joins (a
/// tab's, or a floating pane's), the command source pane it splits from, and
/// the client to auto-focus it for: the client whose input the default source
/// pane takes, else the client the command names, else its issuer while
/// attached, else none. All fields are `Copy`: the target holds no borrow into
/// the session map.
struct NewPaneTarget {
    session_id: SessionId,
    source_pane_id: PaneId,
    layout_area_id: LayoutAreaId,
    focus_client_id: Option<ClientId>,
    /// The client that issued the command, when it came from a client.
    command_source_client_id: Option<ClientId>,
}

/// The resolved concrete target of a [`Command::NewPane`] with a floating
/// placement: everything [`Server::handle_new_floating_pane`] spawns and
/// commits. The `Ok` half of [`Server::resolve_new_floating_pane_target`].
struct NewFloatingPaneTarget {
    session_id: SessionId,
    /// The client the pane is created for; `None` when no client is attached.
    designated_client_id: Option<ClientId>,
    /// The size the pane asks for.
    desired_size: FloatingPaneSize,
    /// The pane's outer size ([`Session::compute_new_floating_pane_size`]).
    solved_size: Size,
    /// The size the pane's PTY spawns at.
    pty_size: PtySize,
    /// The designated client's position for the pane.
    designated_position: FloatingPanePosition,
    /// The pane whose working directory the new pane opens in when its
    /// command names none.
    working_directory_pane_id: Option<PaneId>,
}

/// The resolved target of a [`Command::CloseFloatingPane`]: the session and
/// the floating pane that closes. The `Ok` half of
/// [`Server::resolve_close_floating_pane_target`].
struct CloseFloatingPaneTarget {
    session_id: SessionId,
    floating_pane_id: FloatingPaneId,
}

/// The resolved resize of a floating pane. The `Ok` half of
/// [`Server::resolve_floating_pane_resize`].
struct FloatingPaneResize {
    session_id: SessionId,
    /// The floating pane that the resize changes.
    floating_pane_id: FloatingPaneId,
    /// The client whose stored top-left cell the resize writes. A client that
    /// pinned the floating pane keeps its pinned cell.
    client_id: ClientId,
    /// The floating pane's desired size after the resize.
    desired_size: FloatingPaneSize,
    /// The client's top-left cell after the resize; `None` when the client
    /// reports no pane area and keeps its view.
    top_left_cell: Option<Point>,
}

/// The resolved target of a command that changes one client's own view of a
/// floating pane ([`Command::MoveFloatingPane`], [`Command::SetFloatingPanePinned`],
/// [`Command::ToggleFloatingPanePinned`], [`Command::SetFloatingPaneMinimized`],
/// [`Command::ToggleFloatingPaneMinimized`], and [`Command::FocusPane`],
/// [`Command::TogglePaneFullscreen`] and [`Command::MovePane`] on a pane inside
/// a floating pane): the session that owns the floating pane, the client whose
/// view changes, the floating pane, and the pane the command acts through. The
/// `Ok` half of [`Server::resolve_floating_pane_view_target`], and the floating
/// half of [`ClientViewPaneTarget`].
struct FloatingPaneViewTarget {
    session_id: SessionId,
    client_id: ClientId,
    /// The floating pane whose view changes.
    floating_pane_id: FloatingPaneId,
    /// The pane of `floating_pane_id` that the command names, else the first
    /// pane of the client's focus history inside it.
    pane_id: PaneId,
}

/// The on-or-off state that a command asks for in one client's view of the
/// floating panes: whether a pane is pinned, whether a pane is minimized, or
/// whether every floating pane is minimized.
///
/// [`Command::SetFloatingPanePinned`], [`Command::SetFloatingPaneMinimized`] and
/// [`Command::SetAllFloatingPanesMinimized`] ask for `Set`.
/// [`Command::ToggleFloatingPanePinned`], [`Command::ToggleFloatingPaneMinimized`] and
/// [`Command::ToggleAllFloatingPanesMinimized`] ask for `Toggle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewFlagChange {
    /// Turn the state on with `true`, and off with `false`.
    Set(bool),
    /// Turn the state to the opposite of what the view holds when the command
    /// runs.
    Toggle,
}

impl ViewFlagChange {
    /// Whether the state is on after this change, in a view whose state is
    /// `is_flag_on`: `Set(is_requested_on)` gives `is_requested_on`, and
    /// `Toggle` gives `!is_flag_on`. `Toggle` on a pinned pane gives `false`,
    /// an unpin.
    fn is_flag_on_after(self, is_flag_on: bool) -> bool {
        match self {
            ViewFlagChange::Set(is_requested_on) => is_requested_on,
            ViewFlagChange::Toggle => !is_flag_on,
        }
    }
}

/// The change a [`Command::SetFloatingPanePinned`] or [`Command::ToggleFloatingPanePinned`]
/// makes to the acting client's view of a floating pane.
enum PanePinChange {
    /// Pin the pane at this top-left cell, counted from the client's
    /// pane-area origin.
    Pin(Point),
    /// Unpin the pane. It stays at its pinned cell.
    Unpin,
}

/// The resolved concrete target of a pane-addressed command
/// ([`Command::ClosePane`], [`Command::ResizePane`]): the owning session, the
/// layout tree that holds the pane (a tab's, or a floating pane's), the pane
/// itself, and the client whose input the pane takes when that client's focus
/// picked it. All fields are `Copy`: the target holds no borrow into the
/// session map.
struct PaneTarget {
    session_id: SessionId,
    layout_area_id: LayoutAreaId,
    pane_id: PaneId,
    /// The client whose focused pane `pane_id` is, when the command named no
    /// pane and came from outside an in-session CLI. `None` for a pane the
    /// command named and for an in-session CLI's own pane.
    focusing_client_id: Option<ClientId>,
}

/// The resolved target of a [`Command::ScrollPane`]: the client whose view
/// scrolls, and the pane, tiled or floating. The `Ok` half of
/// [`Server::resolve_scroll_pane_target`].
struct ScrollPaneTarget {
    client_id: ClientId,
    pane_id: PaneId,
}

/// The resolved concrete target of a command that reads or changes one
/// client's own view of a tiled pane ([`Command::FocusPane`],
/// [`Command::TogglePaneFullscreen`], [`Command::MovePane`]): the owning
/// session, the client whose view it is, that client's active tab, and the
/// pane. The tiled half of [`ClientViewPaneTarget`]. All fields are `Copy`:
/// the target holds no borrow into the session map.
struct ClientPaneTarget {
    session_id: SessionId,
    client_id: ClientId,
    tab_id: TabId,
    pane_id: PaneId,
}

/// The pane a command that reads or changes one client's own view acts on:
/// a tiled pane, or a pane inside a floating pane.
/// The `Ok` half of [`Server::resolve_focus_target`] ([`Command::FocusPane`]),
/// [`Server::resolve_fullscreen_target`] ([`Command::TogglePaneFullscreen`])
/// and [`Server::resolve_move_pane_target`] ([`Command::MovePane`]).
enum ClientViewPaneTarget {
    /// A tiled pane in the tab `tab_id` names: the client's active tab, or,
    /// for [`Command::FocusPane`] only, any tab of the session.
    Tiled(ClientPaneTarget),
    /// A pane inside a floating pane the client holds a view of.
    Floating(FloatingPaneViewTarget),
}

/// A resolved [`Command::NewTab`] target: the session the tab joins, the
/// client that switches onto it, the pane area its root pane fills, and the
/// pane whose working directory it opens in when the command names none. The
/// `Ok` half of [`Server::resolve_new_tab_target`].
struct NewTabTarget {
    session_id: SessionId,
    /// `None` when no client is attached and the command names none.
    client_id: Option<ClientId>,
    pane_area: Size,
    working_directory_pane_id: Option<PaneId>,
}

/// A resolved [`Command::FocusTab`] target: the session, the client whose
/// view switches, and the concrete tab the target named. The `Ok` half of
/// [`Server::resolve_focus_tab_target`].
struct FocusTabTarget {
    session_id: SessionId,
    client_id: ClientId,
    tab_id: TabId,
}

/// The resolved source, destination, and acting view for a checked pane
/// placement.
struct PlacePaneTarget {
    session_id: SessionId,
    source_pane_id: PaneId,
    source_tab_id: TabId,
    destination_tab_id: TabId,
    client_id: ClientId,
}

/// The resolved source pane, destination tab and acting client of a dock: a
/// [`Command::PlacePane`] whose source pane is floating and whose target is
/// [`PanePlacementTarget::Tiled`].
struct DockPaneTarget {
    session_id: SessionId,
    source_pane_id: PaneId,
    destination_tab_id: TabId,
    client_id: ClientId,
}

/// A resolved [`Command::PlacePane`] with a [`PanePlacementTarget::Tiled`]
/// target, by the kind of its source pane.
enum ResolvedTiledPlacement {
    /// The source pane is a leaf of a tab.
    TiledSource(PlacePaneTarget),
    /// The source pane is floating: the placement docks it.
    FloatingSource(DockPaneTarget),
}

/// The resolved source pane, the tab or the floating pane that holds it, and
/// the acting client of an undock: a [`Command::PlacePane`] whose target is
/// [`PanePlacementTarget::Floating`].
struct UndockPaneTarget {
    session_id: SessionId,
    source_pane_id: PaneId,
    source_layout_area_id: LayoutAreaId,
    client_id: ClientId,
}

/// The resolved target of a [`Command::DockFloatingPane`]: the dock of every
/// pane of the floating pane `floating_pane_id` at `tiled_placement_target`,
/// with `dock_target` naming the pane the command named, the destination tab
/// and the acting client. The `Ok` half of
/// [`Server::resolve_dock_floating_pane_target`].
struct DockFloatingPaneTarget {
    dock_target: DockPaneTarget,
    floating_pane_id: FloatingPaneId,
    tiled_placement_target: TiledPlacementTarget,
}

impl Server {
    /// Dispatch one command and report its outcome.
    ///
    /// Every mutation enters here; nothing mutates session, layout, or pane
    /// state outside a handler reached through this method. The command is
    /// validated first (target resolution, command source policy). A command
    /// that fails validation changes nothing. A command from a pane acts for the
    /// client that [`Self::resolve_command_source`] names. The state a handler
    /// changes
    /// marks the views that show it at the next
    /// [`mark_changed_views`](Self::mark_changed_views).
    pub(crate) fn dispatch(&mut self, envelope: CommandEnvelope) -> CommandResult {
        self.dispatch_reporting_moved_cells(envelope, None).0
    }

    /// [`dispatch`](Self::dispatch), also handing back the cells a tiled
    /// pane's border moved.
    ///
    /// A command from a client's key binding or mouse that moves the pane
    /// taking that client's input ends the new pane's wait for a person
    /// ([`Server::clear_attention_on_focus_landing`]).
    ///
    /// The second half is `Some` only for an applied [`Command::ResizePane`]
    /// on a tiled pane; every other outcome, a refusal included, gives
    /// `None`. A border asked to move `100` cells into a neighbor with `36`
    /// above its minimum gives `Some(36)`.
    pub(crate) fn dispatch_reporting_moved_cells(
        &mut self,
        envelope: CommandEnvelope,
        input_sequence: Option<NonZeroU64>,
    ) -> (CommandResult, Option<u16>) {
        let command_id = envelope.command_id;
        let envelope = CommandEnvelope::from_parts(
            command_id,
            self.resolve_command_source(envelope.command_source),
            envelope.command,
        );
        if let Err(rejection) = self.validate_command(&envelope) {
            return (Self::reject_command(command_id, rejection), None);
        }
        let landing_client_id = match envelope.command_source {
            CommandSource::KeyBinding { client_id } | CommandSource::Mouse { client_id } => {
                Some(client_id)
            }
            CommandSource::InSessionCli { .. } | CommandSource::ExternalCli { .. } => None,
        };
        let focused_pane_id_before =
            landing_client_id.and_then(|client_id| self.find_active_focused_pane_id(client_id));
        let mut moved_cell_count = None;
        let outcome = match envelope.command {
            Command::NewPane(command_args) => {
                self.handle_new_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::ClosePane(command_args) => {
                self.handle_close_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::ResizePane(command_args) => self
                .handle_resize_pane(command_id, &envelope.command_source, &command_args)
                .map(|(command_result, resize_moved_cell_count)| {
                    moved_cell_count = resize_moved_cell_count;
                    command_result
                }),
            Command::MovePane(command_args) => {
                self.handle_move_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::PlacePane(command_args) => {
                self.apply_place_pane(command_id, &envelope.command_source, &command_args, None)
            }
            Command::TogglePaneFloating => {
                self.handle_toggle_pane_floating(command_id, &envelope.command_source)
            }
            Command::DockFloatingPane(command_args) => {
                self.handle_dock_floating_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::ScrollPane(command_args) => {
                self.handle_scroll_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::MoveFloatingPane(command_args) => {
                self.handle_move_floating_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::SetFloatingPanePinned(command_args) => self.handle_pane_pin_change(
                command_id,
                &envelope.command_source,
                command_args.pane_id,
                ViewFlagChange::Set(command_args.is_pinned),
            ),
            Command::ToggleFloatingPanePinned(command_args) => self.handle_pane_pin_change(
                command_id,
                &envelope.command_source,
                command_args.pane_id,
                ViewFlagChange::Toggle,
            ),
            Command::SetFloatingPaneMinimized(command_args) => self.handle_pane_minimize_change(
                command_id,
                &envelope.command_source,
                command_args.pane_id,
                ViewFlagChange::Set(command_args.is_minimized),
            ),
            Command::ToggleFloatingPaneMinimized(command_args) => self.handle_pane_minimize_change(
                command_id,
                &envelope.command_source,
                command_args.pane_id,
                ViewFlagChange::Toggle,
            ),
            Command::SetAllFloatingPanesMinimized(command_args) => self
                .handle_all_floating_panes_minimize_change(
                    command_id,
                    &envelope.command_source,
                    ViewFlagChange::Set(command_args.is_minimized),
                ),
            Command::ToggleAllFloatingPanesMinimized => self
                .handle_all_floating_panes_minimize_change(
                    command_id,
                    &envelope.command_source,
                    ViewFlagChange::Toggle,
                ),
            Command::CloseFloatingPane(command_args) => {
                self.handle_close_floating_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::FocusPane(command_args) => {
                self.handle_focus_pane(command_id, &envelope.command_source, &command_args)
            }
            Command::NewTab(command_args) => {
                self.handle_new_tab(command_id, &envelope.command_source, &command_args)
            }
            Command::CloseTab(command_args) => {
                self.handle_close_tab(command_id, &envelope.command_source, &command_args)
            }
            Command::FocusTab(command_args) => {
                self.handle_focus_tab(command_id, &envelope.command_source, &command_args)
            }
            Command::WriteToPane(command_args) => self.handle_write_to_pane(
                command_id,
                &envelope.command_source,
                &command_args,
                input_sequence,
            ),
            Command::ToggleLockMode(command_args) => {
                self.handle_toggle_lock_mode(command_id, &envelope.command_source, &command_args)
            }
            Command::SetLockMode(command_args) => {
                self.handle_set_lock_mode(command_id, &envelope.command_source, &command_args)
            }
            Command::ToggleMouseSelect => {
                self.handle_toggle_mouse_select(command_id, &envelope.command_source)
            }
            Command::Visual(command) => {
                self.handle_visual(command_id, &envelope.command_source, &command)
            }
            Command::Quit(command_args) => {
                self.handle_quit(command_id, &envelope.command_source, &command_args)
            }
            Command::KillSession => Ok(self.handle_kill_session(command_id)),
            Command::Detach(command_args) => {
                self.handle_detach(command_id, &envelope.command_source, &command_args)
            }
            Command::DetachAll => self.handle_detach_all(command_id, &envelope.command_source),
            Command::TogglePaneFullscreen(command_args) => self.handle_toggle_pane_fullscreen(
                command_id,
                &envelope.command_source,
                &command_args,
            ),
            Command::MoveTab(command_args) => {
                self.handle_move_tab(command_id, &envelope.command_source, &command_args)
            }
            Command::SwitchSession(command_args) => {
                self.handle_switch_session(command_id, &envelope.command_source, &command_args)
            }
        };
        if let Some(client_id) = landing_client_id {
            self.clear_attention_on_focus_landing(client_id, focused_pane_id_before);
        }
        match outcome {
            Ok(command_result) => (command_result, moved_cell_count),
            Err(rejection) => (Self::reject_command(command_id, rejection), None),
        }
    }

    /// The client a command came from, for commands that act on that client's
    /// own state only, such as a highlight. A command source with no client
    /// gets [`RejectReason::SourceClientStale`]; no other attached client
    /// stands in for it.
    ///
    /// [`Self::resolve_target`] calls it for the selection commands, and the
    /// handlers call it again to get the id.
    fn resolve_issuing_client_id(command_source: &CommandSource) -> Result<ClientId, Rejection> {
        command_source
            .get_client_id()
            .ok_or_else(|| Rejection::from_reason(RejectReason::SourceClientStale))
    }

    /// Confirm `pane_id` still exists in the session `client_id` is attached to.
    fn validate_pane_exists(&self, client_id: ClientId, pane_id: PaneId) -> Result<(), Rejection> {
        let is_pane_present = self
            .get_session_for_client(client_id)
            .is_some_and(|session| session.panes.get_pane_record_by_id(pane_id).is_some());
        if is_pane_present {
            Ok(())
        } else {
            Err(Rejection::from_reason(RejectReason::TargetGone))
        }
    }

    /// Turn a [`Rejection`] into a [`CommandResult::Rejected`] keyed to
    /// `command_id`.
    ///
    /// Every rejection a handler or validation produces is built here, and
    /// logged here at `warn`: the command did not apply, state is untouched,
    /// and the session carries on. A border that cannot move one cell
    /// ([`Rejection::from_unmovable_border`]) is not logged.
    fn reject_command(command_id: CommandId, rejection: Rejection) -> CommandResult {
        if rejection.should_log {
            tracing::warn!(
                command_id = %command_id,
                reason = %rejection.reason,
                help = rejection.help.as_deref(),
                "command rejected"
            );
        }
        CommandResult::Rejected {
            command_id,
            reason: rejection.reason,
            help: rejection.help,
        }
    }

    /// Seal `emitted_events` as one committed transaction keyed to
    /// `command_id`, with no session named for a floating pane reflow
    /// ([`Self::commit_events_with_floating_reflow`]).
    fn commit_events(
        &mut self,
        command_id: CommandId,
        emitted_events: Vec<Event>,
    ) -> CommandResult {
        self.commit_events_with_floating_reflow(command_id, None, emitted_events)
    }

    /// Set each [`Event::PanePlacementCommitted`] in `emitted_events` as the
    /// last placement
    /// ([`Tab::set_last_pane_placement`](koshi_session::session::state::Tab::set_last_pane_placement))
    /// of its source tab and of its destination tab. A tab that no session
    /// holds, such as a source tab the placement closed, takes none.
    fn record_tab_placements(&mut self, emitted_events: &[Event]) {
        for emitted_event in emitted_events {
            let Event::PanePlacementCommitted(pane_placement_committed) = emitted_event else {
                continue;
            };
            for tab_id in [
                pane_placement_committed.source_tab_id,
                pane_placement_committed.destination_tab_id,
            ]
            .into_iter()
            .flatten()
            {
                if let Some(tab) = self
                    .session_by_id
                    .values_mut()
                    .find_map(|session| session.tabs.get_mut(&tab_id))
                {
                    tab.set_last_pane_placement(LastPanePlacement {
                        command_id: pane_placement_committed.command_id,
                        source_pane_ids: pane_placement_committed.source_pane_ids.clone(),
                    });
                }
            }
        }
    }

    /// Seal `emitted_events` as one committed transaction keyed to
    /// `command_id`: emit each event into a fresh [`TransactionScope`] in
    /// order, then commit it on the server's event bus and recent-events ring
    /// ([`TransactionScope::commit`]). An empty `emitted_events` commits an
    /// empty batch.
    ///
    /// Before the seal, each tab that a committed placement names records that
    /// placement ([`Self::record_tab_placements`]), and the floating panes
    /// reflow once
    /// ([`Self::reflow_floating_panes`]) in `floating_reflow_session_id`, then
    /// in each other session where `emitted_events` holds an
    /// [`Event::FloatingPaneMinimizedChanged`]. The events of each reflow
    /// follow the command's own events in the batch. Example: client A
    /// restores a floating pane that only client B showed, and A's own solve
    /// draws a pane of it at `46x9` → the batch ends with the
    /// [`Event::PtyResized`] that gives that pane `46x9`.
    fn commit_events_with_floating_reflow(
        &mut self,
        command_id: CommandId,
        floating_reflow_session_id: Option<SessionId>,
        mut emitted_events: Vec<Event>,
    ) -> CommandResult {
        self.record_tab_placements(&emitted_events);
        let mut reflowed_session_ids: Vec<SessionId> =
            floating_reflow_session_id.into_iter().collect();
        for emitted_event in &emitted_events {
            let Event::FloatingPaneMinimizedChanged(minimized_change) = emitted_event else {
                continue;
            };
            let Some(session) = self.get_session_for_client(minimized_change.client_id) else {
                continue;
            };
            if !reflowed_session_ids.contains(&session.session_id) {
                reflowed_session_ids.push(session.session_id);
            }
        }
        for session_id in reflowed_session_ids {
            let pty_backend = Arc::clone(self.get_pty_backend());
            self.reflow_floating_panes(pty_backend.as_ref(), session_id, &mut emitted_events);
        }
        let mut scope = TransactionScope::new();
        for event in emitted_events {
            scope.emit(event);
        }
        scope.commit(command_id, &mut self.event_bus, &self.recent_event_ring)
    }

    /// Launch a pane's child process, mapping a backend failure onto the shared
    /// "failed to launch" rejection. Every launch-then-commit path calls this
    /// before mutating any session state.
    fn spawn_child(
        backend: &dyn PtyBackend,
        pane_id: PaneId,
        spawn_spec: SpawnSpec,
        pty_size: PtySize,
    ) -> Result<(), Rejection> {
        backend
            .spawn_pane(pane_id, spawn_spec, pty_size)
            .map_err(|_| {
                Rejection::from_reason_and_help(
                    RejectReason::InvalidState,
                    "failed to launch the pane's process",
                )
            })
    }

    /// Add koshi's configured terminal identity — `TERM` and `COLORTERM` from
    /// the `terminal` config section — to a spawned child's environment overlay,
    /// filling each only when the pane's own environment variables have not
    /// already set it: an explicit per-pane value is kept.
    pub(crate) fn apply_terminal_identity_environment_variables(
        &self,
        mut environment_variables: BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        environment_variables
            .entry("TERM".to_string())
            .or_insert_with(|| self.config.terminal.term.clone());
        environment_variables
            .entry("COLORTERM".to_string())
            .or_insert_with(|| self.config.terminal.colorterm.clone());
        environment_variables
    }

    /// The spawn spec for a default-shell pane: the configured
    /// `terminal.default_shell` when set, otherwise the platform default from
    /// `$SHELL` / `%COMSPEC%`. Either way it carries koshi's terminal identity
    /// in its environment.
    pub(crate) fn build_default_shell_spec(
        &self,
        working_directory: Option<PathBuf>,
        environment_variables: BTreeMap<String, String>,
    ) -> SpawnSpec {
        let environment_variables =
            self.apply_terminal_identity_environment_variables(environment_variables);
        match &self.config.terminal.default_shell {
            Some(program) => SpawnSpec::from_shell_program(
                PathBuf::from(program),
                working_directory,
                environment_variables,
            ),
            None => SpawnSpec::build_default_shell(working_directory, environment_variables),
        }
    }

    /// The live working directory of `pane`, best answer first: the shell's
    /// own OSC 7 report (when it names this machine), then the OS's answer
    /// for the child process, then the directory the pane was spawned in.
    /// `None` when nothing knows — a spawn using this then inherits koshi's
    /// own directory. Every answer is already at hand or one non-blocking
    /// OS call.
    pub(super) fn resolve_pane_working_directory(
        &self,
        session_id: SessionId,
        pane_id: PaneId,
    ) -> Option<PathBuf> {
        if let Some(reported_working_directory) = self
            .terminal_engine_by_pane_id
            .get(&pane_id)
            .and_then(|engine| engine.get_terminal_state().get_current_working_directory())
        {
            if is_local_host(reported_working_directory.get_host()) {
                return Some(
                    reported_working_directory
                        .get_working_directory_path()
                        .to_path_buf(),
                );
            }
        }
        if let Some(working_directory) = self.get_pty_backend().find_live_working_directory(pane_id)
        {
            return Some(working_directory);
        }
        self.session_by_id
            .get(&session_id)?
            .panes
            .get_pane_record_by_id(pane_id)?
            .working_directory
            .clone()
    }

    /// Mark the process for immediate teardown: the event loop polls the quit
    /// request before it waits for an event and after each event batch, exits
    /// once [`is_awaiting_client`](Server::is_awaiting_client) is false, and teardown
    /// group-kills every pane's child without the graceful window.
    pub(crate) fn request_quit(&mut self) {
        self.request_graceful_quit();
        self.should_shutdown_immediately = true;
    }

    /// Mark the process for teardown, keeping the graceful window: the event loop exits as above,
    /// and teardown asks each pane's process group to stop and waits up to
    /// [`GRACEFUL_TIMEOUT_DURATION`] before
    /// group-killing it; a stop request that cannot be delivered goes straight to the group-kill.
    pub(crate) fn request_graceful_quit(&mut self) {
        self.is_quit_requested = true;
    }

    /// Handle [`Command::Quit`]: remove the client
    /// [`Server::resolve_target_client`] resolves — the named client, else the
    /// issuer while it is attached, else the session's sole attached client —
    /// through the same detach [`Command::Detach`] runs
    /// ([`Server::handle_client_detach`]). `auto-close-session` then decides
    /// what happens to the session left behind: with the setting on and no
    /// other client attached the session ends, keeping the graceful window;
    /// with the setting off, or with another client still attached, the session
    /// and its panes keep running. A client whose record came across a restart
    /// and has not attached again is refused with [`RejectReason::InvalidState`]
    /// `client <id> is reconnecting`, and keeps its record.
    ///
    /// Example: with alice and bob attached,
    /// `koshi actions run core:quit --client <alice>` removes alice, and the
    /// session keeps running for bob.
    fn handle_quit(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        command_args: &QuitArgs,
    ) -> Result<CommandResult, Rejection> {
        let session = Self::require_session(self.resolve_acting_session(command_source)?)?;
        let client_id =
            self.resolve_target_client(command_args.client_id, command_source, session)?;

        let emitted_events = self.handle_client_detach(client_id);
        Ok(self.commit_events(command_id, emitted_events))
    }

    /// Handle [`Command::KillSession`]: end the session at once
    /// ([`Self::request_quit`]), whichever clients are attached.
    fn handle_kill_session(&mut self, command_id: CommandId) -> CommandResult {
        self.request_quit();
        CommandResult::Ok {
            command_id,
            emitted_events: Vec::new(),
        }
    }

    /// Handle [`Command::Detach`]: remove the resolved client from the session
    /// and reconcile the tab it was viewing
    /// ([`Server::handle_client_detach`]). The session and its panes keep
    /// running; the other clients keep their records.
    ///
    /// The client is resolved through
    /// [`Server::resolve_target_client`], the same call validation made. A
    /// client whose record came across a restart and has not attached again is
    /// refused with [`RejectReason::InvalidState`] `client <id> is
    /// reconnecting`, and keeps its record.
    fn handle_detach(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        command_args: &DetachArgs,
    ) -> Result<CommandResult, Rejection> {
        let session = Self::require_session(self.resolve_acting_session(command_source)?)?;
        let client_id =
            self.resolve_target_client(command_args.client_id, command_source, session)?;

        let emitted_events = self.handle_client_detach(client_id);
        Ok(self.commit_events(command_id, emitted_events))
    }

    /// Handle [`Command::SwitchSession`]: tell one client to leave this
    /// session for the target `command_args` names.
    ///
    /// The client is resolved by [`Server::resolve_target_client`], the same
    /// call validation made: a named client must be attached here, and no name
    /// means the issuing client. A client whose record came across a restart
    /// and has not attached again is refused with [`RejectReason::InvalidState`]
    /// `client <id> is reconnecting`. This reads no other session and reaches
    /// no other process; it puts the move on the client's own subscriber
    /// queues, with the pane of an in-session command, and that client attaches
    /// from there.
    ///
    /// A move to this session's own `session_id` with no `owner_user_id` is
    /// sent, then refused with `this client is already in that session`: the
    /// client cancels a move under way. A move that names an `owner_user_id`
    /// is sent whatever its `session_id`. A move to a saved server is sent as
    /// it is: the answer is the same whatever the client's machine holds. A
    /// client whose queue is full is refused: the move is dropped there and
    /// never replayed.
    ///
    /// The client leaving is an ordinary detach, so `auto-close-session` ends
    /// this session when the client that moved was the last one attached.
    fn handle_switch_session(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        command_args: &SwitchSessionArgs,
    ) -> Result<CommandResult, Rejection> {
        let session = Self::require_session(self.resolve_acting_session(command_source)?)?;
        let is_own_session = matches!(
            command_args.target,
            SwitchTarget::Session { session_id, owner_user_id: None, .. }
                if session_id == session.session_id
        );
        let client_id =
            self.resolve_target_client(command_args.client_id, command_source, session)?;
        let pane_id = match command_source {
            CommandSource::InSessionCli { pane_id, .. } => Some(*pane_id),
            CommandSource::KeyBinding { .. }
            | CommandSource::Mouse { .. }
            | CommandSource::ExternalCli { .. } => None,
        };
        let is_move_sent = self.send_switch(client_id, &command_args.target, pane_id);
        if is_own_session {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                "this client is already in that session",
            ));
        }
        if !is_move_sent {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                "The client is too far behind to be moved right now. Try again.",
            ));
        }
        tracing::info!(
            command_id = %command_id,
            client_id = %client_id,
            "a client was told to move"
        );
        Ok(CommandResult::Ok {
            command_id,
            emitted_events: Vec::new(),
        })
    }

    /// Handle [`Command::DetachAll`]: remove every client attached to the
    /// acting session ([`Server::detach_every_client`]), and report the events
    /// that emitted. A session with no attached client emits nothing.
    ///
    /// Validation refuses the command, and no client is detached, while a
    /// client of the session came across a restart and has not attached again:
    /// [`RejectReason::InvalidState`] `client <id> is reconnecting`.
    fn handle_detach_all(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
    ) -> Result<CommandResult, Rejection> {
        let session = Self::require_session(self.resolve_acting_session(command_source)?)?;
        let client_ids: Vec<ClientId> = session
            .clients
            .list_attached_clients()
            .map(|client| client.get_client_id())
            .collect();

        let session_id = session.session_id;
        let emitted_events = self.detach_every_client(session_id, &client_ids);
        Ok(self.commit_events(command_id, emitted_events))
    }

    /// The size each of `tab_id`'s panes must be given, once every client
    /// viewing the tab has had its say. Empty when the tab is gone or no client
    /// views it; `None` for a pane no viewer draws, which keeps that pane's PTY
    /// at its current size.
    ///
    /// **A pane's PTY has exactly one size, but its viewers may disagree about
    /// its rect** — zoom is per-client, so client A can have pane X filling the
    /// tab while client B has it tiled in a corner. The size handed to X's child
    /// is the **smallest** rect among the clients who actually draw X and count
    /// ([`SmallestViewerSize`]): a client that can pan counts only while every
    /// client that draws X can. Each viewer draws the tab with its own solve
    /// ([`Session::compute_client_solve`]): a tiled viewer opens in each stack
    /// the member its focus history picks, and a zoomed viewer solves its zoom
    /// at its own pane area. A viewer that draws X as a stack header only does
    /// not count toward X's size.
    ///
    /// A client zoomed on some *other* pane draws X not at all, so it is not
    /// one of the viewers this minimum is taken over, and its area does not
    /// bound X.
    ///
    /// When exactly one client views the tab (the common case), the minimum is
    /// that client's own rect and a zoom gives its pane the whole tab.
    ///
    /// Only the returned rect's SIZE is meaningful: its origin is whatever the
    /// first drawing viewer placed it at, and every consumer here reads the size
    /// alone ([`compute_pty_size`]).
    fn compute_tab_content_rects(session: &Session, tab_id: TabId) -> Vec<(PaneId, Option<Rect>)> {
        let per_viewer_content_rects: Vec<ViewerContentRects> = session
            .clients
            .list_attached_clients()
            .filter(|client| client.get_active_tab_id() == tab_id)
            .filter_map(|client| {
                session
                    .compute_client_solve(client, tab_id)
                    .map(|client_solve| (client.can_pan_panes(), list_content_rects(&client_solve)))
            })
            .collect();
        Self::merge_smallest_content_rects(&per_viewer_content_rects)
    }

    /// Each pane of the first viewer's content rects in
    /// `per_viewer_content_rects`, in that viewer's order, with the size of its
    /// content rect over the viewers that draw content for it and count
    /// ([`SmallestViewerSize`]), at the origin `(0, 0)`. `None` for a pane no
    /// viewer draws content for. Empty when `per_viewer_content_rects` is
    /// empty.
    ///
    /// Viewers `[(a, 80x20), (b, None)]` and `[(b, 30x10), (a, 60x24)]` give
    /// `[(a, 60x20), (b, 30x10)]`. The same two viewers, the second one able to
    /// pan, give `[(a, 80x20), (b, 30x10)]`.
    fn merge_smallest_content_rects(
        per_viewer_content_rects: &[ViewerContentRects],
    ) -> Vec<(PaneId, Option<Rect>)> {
        // No viewer gives an empty list.
        let Some((_, first_viewer_content_rects)) = per_viewer_content_rects.first() else {
            return Vec::new();
        };

        // Keys each pane's smallest content size by its pane id, in any order
        // of the panes in each viewer's list.
        let mut smallest_content_size_by_pane_id: HashMap<PaneId, SmallestViewerSize> =
            HashMap::with_capacity(first_viewer_content_rects.len());
        for (can_pan_panes, viewer_content_rects) in per_viewer_content_rects {
            for &(pane_id, content_rect) in viewer_content_rects {
                // A viewer that draws no content for the pane adds nothing.
                if let Some(rect) = content_rect {
                    smallest_content_size_by_pane_id
                        .entry(pane_id)
                        .or_default()
                        .add_viewer(*can_pan_panes, rect.size);
                }
            }
        }

        // Lists the panes in the first viewer's order.
        first_viewer_content_rects
            .iter()
            .map(|&(pane_id, _)| {
                let smallest_content_size = smallest_content_size_by_pane_id
                    .get(&pane_id)
                    .and_then(|smallest_content_size| smallest_content_size.get_size());
                (
                    pane_id,
                    smallest_content_size.map(Rect::from_size_at_origin),
                )
            })
            .collect()
    }

    /// The target session borrowed mutably, plus the size `tab_id` is
    /// currently solved against ([`Session::get_tab_size`]). Rejects with
    /// [`RejectReason::TargetNotFound`] when the session is gone, and with
    /// [`RejectReason::InvalidState`] `pane's tab is not viewed by any client`
    /// when no attached client contributes a pane area to the tab.
    fn resolve_session_and_tab_size(
        &mut self,
        session_id: SessionId,
        tab_id: TabId,
    ) -> Result<(&mut Session, Size), Rejection> {
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        let tab_size = session.get_tab_size(tab_id).ok_or_else(|| {
            Rejection::from_reason_and_help(RejectReason::InvalidState, TAB_NOT_VIEWED_HELP)
        })?;
        Ok((session, tab_size))
    }

    /// Solve `tab_id` again at its tab size ([`Session::refresh_tab_layout`]),
    /// appending the events of that solve, then reflow the tab's live PTYs to
    /// the solve when a client still views it, appending one
    /// [`Event::PtyResized`] per pane actually resized.
    ///
    /// First sets [`Session::get_tab_cell_size`] on the terminal engine of each
    /// pane in the tab ([`Self::update_pane_cell_sizes`]); with no reported
    /// cell size, each engine keeps its own. A tab no viewer contributes a
    /// pane area to has no
    /// [`Session::get_tab_size`] and keeps its PTY sizes. Every live pane of
    /// the tab whose PTY size changed is resized; none is skipped. A session or
    /// tab this server does not hold changes nothing.
    pub(crate) fn reflow_tab_if_viewed(
        &mut self,
        backend: &dyn PtyBackend,
        session_id: SessionId,
        tab_id: TabId,
        emitted_events: &mut Vec<Event>,
    ) {
        let Some(session) = self.session_by_id.get_mut(&session_id) else {
            return;
        };
        emitted_events.extend(session.refresh_tab_layout(tab_id));
        self.reflow_tab_pty_sizes(backend, session_id, tab_id, emitted_events);
    }

    /// Reflow a tab after one client's view changed: empty only that client's
    /// kept solve, hand its suppressed focus on against `previous_solve`, then
    /// resize the tab's PTYs to the rects every viewer now draws.
    pub(crate) fn reflow_tab_after_client_view_change(
        &mut self,
        backend: &dyn PtyBackend,
        session_id: SessionId,
        tab_id: TabId,
        client_id: ClientId,
        previous_solve: Option<LayoutSolve>,
        emitted_events: &mut Vec<Event>,
    ) {
        let Some(session) = self.session_by_id.get_mut(&session_id) else {
            return;
        };
        emitted_events.extend(session.refresh_tab_layout_for_client(
            tab_id,
            client_id,
            previous_solve,
        ));
        self.reflow_tab_pty_sizes(backend, session_id, tab_id, emitted_events);
    }

    fn reflow_tab_pty_sizes(
        &mut self,
        backend: &dyn PtyBackend,
        session_id: SessionId,
        tab_id: TabId,
        emitted_events: &mut Vec<Event>,
    ) {
        let Some(session) = self.session_by_id.get_mut(&session_id) else {
            return;
        };
        let tab_cell_size = session.get_tab_cell_size(tab_id);
        let leaf_pane_ids = session
            .tabs
            .get(&tab_id)
            .map(|tab| tab.get_layout_tree().list_leaf_pane_ids())
            .unwrap_or_default();
        let content_rects = session
            .get_tab_size(tab_id)
            .map(|_| Self::compute_tab_content_rects(session, tab_id));
        if let Some(cell_size) = tab_cell_size {
            self.update_pane_cell_sizes(&leaf_pane_ids, cell_size);
        }
        if let Some(content_rects) = content_rects {
            self.reflow_changed(backend, content_rects, emitted_events);
        }
    }

    /// Solve every floating pane of `session_id` against its floating
    /// viewport, then resize each live PTY whose size changed,
    /// appending the events of the solve, then one [`Event::PtyResized`] per
    /// resized pane: the floating panes in the order they were created, and
    /// each one's panes in layout order.
    ///
    /// First sets [`Session::get_floating_cell_size`] on each floating pane's
    /// terminal engine ([`Self::update_pane_cell_sizes`]); with no reported
    /// cell size, each engine keeps its own.
    /// [`Session::update_floating_pane_sizes`] solves each floating pane and
    /// its tree with the session's pane sizing against the floating viewports
    /// of the clients that show it ([`Session::compute_floating_pane_viewport`]),
    /// and returns the events of each client focus that moves off a pane the
    /// solve of its floating pane suppresses, whether or not that solve
    /// changed. With no client attached, or no client with a floating
    /// viewport, every solved size stays as it is.
    ///
    /// Then the PTY of each pane of a floating pane takes the smallest content
    /// rect that an attached client with a floating viewport, and that shows
    /// the floating pane ([`Client::is_floating_pane_shown`]), draws it at,
    /// each client by its own solve of the floating pane
    /// ([`Session::compute_client_floating_pane_solve`],
    /// [`Self::merge_smallest_content_rects`]). A client that holds the
    /// floating pane minimized does not count: client A holds
    /// `stack(vim, logs)` minimized with `vim` expanded, and client B shows it
    /// with `logs` expanded at `46x9` → `logs` takes `46x9`, and `vim` keeps
    /// its PTY size. While no client with a floating viewport shows the
    /// floating pane, every client with a floating viewport counts, each by
    /// its own solve. A client that can pan counts only while every client
    /// that draws the pane can ([`SmallestViewerSize`]). With no attached
    /// client that has a floating viewport, each pane takes its content rect in
    /// the floating pane's own solve
    /// ([`FloatingPane::get_layout_solve`](koshi_session::session::state::FloatingPane::get_layout_solve)).
    /// A pane suppressed in every such solve keeps its PTY size. A `40x12`
    /// floating pane of one pane gives `38x9`. A pane undocked while no client
    /// has a floating viewport resizes from its tiled size to its content rect
    /// in the floating pane's own solve. A session this server does not hold
    /// changes nothing.
    pub(crate) fn reflow_floating_panes(
        &mut self,
        backend: &dyn PtyBackend,
        session_id: SessionId,
        emitted_events: &mut Vec<Event>,
    ) {
        let Some(session) = self.session_by_id.get(&session_id) else {
            return;
        };
        if let Some(cell_size) = session.get_floating_cell_size() {
            let floating_set_pane_ids = session.floating_set.list_pane_ids();
            self.update_pane_cell_sizes(&floating_set_pane_ids, cell_size);
        }
        let Some(session) = self.session_by_id.get_mut(&session_id) else {
            return;
        };
        emitted_events.extend(session.update_floating_pane_sizes());
        let session = &*session;
        let floating_viewers: Vec<&Client> = session
            .clients
            .list_attached_clients()
            .filter(|client| client.get_floating_viewport().is_some())
            .collect();
        let content_rects: Vec<(PaneId, Option<Rect>)> = session
            .floating_set
            .list_floating_panes()
            .iter()
            .flat_map(|floating_pane| {
                let floating_pane_id = floating_pane.get_floating_pane_id();
                let is_shown_by_floating_viewer = floating_viewers
                    .iter()
                    .any(|client| client.is_floating_pane_shown(floating_pane_id));
                let per_viewer_content_rects: Vec<ViewerContentRects> = floating_viewers
                    .iter()
                    .filter(|client| {
                        !is_shown_by_floating_viewer
                            || client.is_floating_pane_shown(floating_pane_id)
                    })
                    .filter_map(|client| {
                        session
                            .compute_client_floating_pane_solve(client, floating_pane_id)
                            .map(|client_solve| {
                                (client.can_pan_panes(), list_content_rects(client_solve))
                            })
                    })
                    .collect();
                if per_viewer_content_rects.is_empty() {
                    list_content_rects(floating_pane.get_layout_solve())
                } else {
                    Self::merge_smallest_content_rects(&per_viewer_content_rects)
                }
            })
            .collect();
        self.reflow_changed(backend, content_rects, emitted_events);
    }

    /// Set `cell_size` on the terminal engine of each of `pane_ids`, and mark
    /// the views that show a pane changed ([`Self::mark_views_showing_pane`])
    /// when its engine held another cell size. A pane with no engine changes
    /// nothing.
    fn update_pane_cell_sizes(&mut self, pane_ids: &[PaneId], cell_size: PixelCellSize) {
        for &pane_id in pane_ids {
            let Some(engine) = self.terminal_engine_by_pane_id.get_mut(&pane_id) else {
                continue;
            };
            if engine.get_terminal_state().get_cell_size() == Some(cell_size) {
                continue;
            }
            engine.set_cell_size(cell_size);
            self.mark_views_showing_pane(pane_id);
        }
    }

    /// Resize the live PTYs in `content_rects` whose size actually changed, routing the
    /// batch through the shared [`resize_for_layout_change`] executor and pushing
    /// one [`Event::PtyResized`] per pane it resized.
    ///
    /// A pane is passed to the executor only when it has a content rect, has a
    /// live handle, and its new [`compute_pty_size`] differs from its
    /// `pty_size_by_pane_id` entry.
    /// A pane with no content rect, and a pane whose size is unchanged, is left
    /// alone. The executor is stateless; this owns the last-set-size cache
    /// and the terminal-engine map, and for every pane it resizes it updates
    /// the cache, resizes that pane's engine grid to the same size, and marks
    /// the views that show the pane changed
    /// ([`Self::mark_views_showing_pane`]).
    fn reflow_changed(
        &mut self,
        backend: &dyn PtyBackend,
        content_rects: Vec<(PaneId, Option<Rect>)>,
        emitted_events: &mut Vec<Event>,
    ) {
        let resize_candidates: Vec<(PaneId, Option<Rect>)> = content_rects
            .into_iter()
            .filter(|&(pane_id, content_rect)| {
                let Some(content_rect) = content_rect else {
                    return false;
                };
                self.live_pane_ids.contains(&pane_id)
                    && self.pty_size_by_pane_id.get(&pane_id)
                        != Some(&compute_pty_size(content_rect))
            })
            .collect();
        for resize_outcome in resize_for_layout_change(backend, resize_candidates) {
            if let Some(pty_size) = resize_outcome.applied_pty_size {
                self.pty_size_by_pane_id
                    .insert(resize_outcome.pane_id, pty_size);
                if let Some(engine) = self
                    .terminal_engine_by_pane_id
                    .get_mut(&resize_outcome.pane_id)
                {
                    engine.resize_terminal_state(pty_size);
                }
                self.mark_views_showing_pane(resize_outcome.pane_id);
                emitted_events.push(Event::PtyResized(PtyResized {
                    pane_id: resize_outcome.pane_id,
                    pty_size,
                }));
            }
        }
    }
}

impl Server {
    /// End `pane_id`'s child under `kill_policy` on a thread of its own, and
    /// keep that thread in `pane_kill_threads` until
    /// [`Self::wait_for_pane_kills`] joins it. The threads that already ended
    /// leave `pane_kill_threads` first.
    ///
    /// A graceful kill sleeps out its grace window on that thread while the
    /// dispatcher keeps draining. The kill also purges the backend's own entry
    /// for the pane, even when the child already exited.
    ///
    /// When the operating system starts no thread, such as at the process's
    /// thread limit, the kill runs on this thread and blocks the dispatcher for
    /// the grace window.
    pub(super) fn kill_pane_off_thread(&mut self, pane_id: PaneId, kill_policy: KillPolicy) {
        self.pane_kill_threads
            .retain(|pane_kill_thread| !pane_kill_thread.is_finished());
        let pty_backend = Arc::clone(self.get_pty_backend());
        match thread::Builder::new().spawn(move || {
            let _ = pty_backend.kill_pane(pane_id, kill_policy);
        }) {
            Ok(pane_kill_thread) => self.pane_kill_threads.push(pane_kill_thread),
            Err(_) => {
                let _ = self.get_pty_backend().kill_pane(pane_id, kill_policy);
            }
        }
    }
}

/// Whether an OSC 7 report's host names this machine: no authority (`None`,
/// which `file:///path` gives), a loopback name ([`is_loopback_host`]), or this
/// machine's own hostname ([`is_own_hostname`]). Every other host is `false`.
pub(crate) fn is_local_host(host: Option<&str>) -> bool {
    host.is_none_or(|host| is_loopback_host(host) || is_own_hostname(host))
}

/// Whether `host` names the machine that reads it, whichever that is:
/// `localhost` in any case, or any loopback IP address.
///
/// A loopback address counts however it is written: `127.0.0.1`, any other
/// address of `127.0.0.0/8`, `::1`, and `0:0:0:0:0:0:0:1`, each bare or
/// bracketed as the URI form writes it (`file://[::1]/…`).
fn is_loopback_host(host: &str) -> bool {
    let bare_host = host
        .strip_prefix('[')
        .and_then(|bracketed_host| bracketed_host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || bare_host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Whether `host` is this machine's own hostname, in any case.
fn is_own_hostname(host: &str) -> bool {
    koshi_pty::working_directory::get_local_hostname()
        .is_some_and(|local_hostname| local_hostname.eq_ignore_ascii_case(host))
}

mod client;
pub(crate) mod client_action;
pub mod download_offer;
pub(crate) mod forward_start;
mod pane;
pub mod port_detection;
mod resolve;
mod tab;
pub(crate) mod viewer_requests;
pub(crate) mod viewer_sockets;
mod visual;

#[cfg(test)]
pub(crate) mod tests;
