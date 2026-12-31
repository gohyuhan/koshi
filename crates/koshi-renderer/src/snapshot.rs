//! The render snapshot: an immutable, read-only picture of one frame that the
//! runtime hands to the renderer.
//!
//! The runtime owns the live, mutating state (sessions, tabs, panes, terminal
//! grids, cursor, focus, layout). The renderer only draws. The runtime freezes
//! the current instant into a [`RenderSnapshot`] and passes it over; the
//! renderer reads the snapshot and nothing else.
//!
//! Everything here is a plain data package: scalar copies of the live state,
//! plus each visible row as a shared [`RowSnapshot`], so cloning a built
//! snapshot copies no cell. The snapshot is built and read in the same
//! process; a client in another process is served the same frame as a
//! [`Delivery::Frame`], which its connection thread turns into koshi-ipc's
//! wire form.
//!
//! This module defines the *shape*. The runtime-side builder fills it from
//! live state and renderer modules draw from it. This DTO is their contract.
//!
//! A frame also carries a few fields nothing draws: the terminal modes on
//! [`PaneSnapshot`] that say where a mouse event over a pane goes, and the line
//! number its top visible row is. A viewer copies them into a [`MouseFrame`] as
//! it paints, with the [`ViewerChrome`] it paints, and answers the next mouse
//! event from that.
//!
//! Other things about a frame come from the viewer instead, as a
//! [`ViewerChrome`]: the pane its pointer is over, the placement handle it
//! shows or marks, its input mode, its pane placement preview, where its tab strip is
//! scrolled to, whether it is dialing the session again, and where it draws a
//! floating pane it moves. The session stores none of them.

use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use koshi_config::types::ToastPosition;
use koshi_core::action::ActionReference;
use koshi_core::attention::HeldPane;
use koshi_core::client::ClientOrigin;
use koshi_core::constant::FLOATING_TITLEBAR_STRIP_ROW_COUNT;
use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::event::{
    HeldCommandRejection, LastPanePlacement, PaneAttentionCleared, PaneAttentionRaised,
    PaneRemoved, RejectReason, SubscriberLagged,
};
use koshi_core::geometry::{Point, Rect, Size};
use koshi_core::ids::{ClientId, CommandId, FloatingPaneId, PaneId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::mouse::MouseTracking;
use koshi_core::notification::{NotificationEntry, NotificationId, NotificationQueue};
use koshi_layout::content::list_content_rects;
use koshi_layout::mode::LayoutMode;
use koshi_layout::placement::{PlacementTabSizes, SwapTabSizes};
use koshi_layout::regions::SolvedRegions;
use koshi_layout::solver::{LayoutSolve, PaneSizing, StackHeader, PANE_BORDER_SIZE};
use koshi_layout::tree::LayoutNode;
use koshi_terminal::graphics::{
    ImageAction, ImageRecord, MAX_IMAGE_BYTE_COUNT, MAX_IMAGE_PIXEL_COUNT,
    MAX_IMAGE_SIDE_PIXEL_COUNT,
};
use koshi_terminal::grid::row_snapshot::RowSnapshot;
use koshi_terminal::grid::state::{Cell, Grid};
use koshi_terminal::state::{CursorShape, ImagePlacement, ImagePlacementId};
use koshi_terminal::style::HyperlinkId;

use crate::hit_test::{compute_frame_pane_area, compute_viewport_area};
use crate::notification::NotificationCardRow;
use crate::prompt_card::PromptCard;
use crate::region::{solve_core_regions, LinkTag, TablineInputs};
use crate::render::TooltipHover;
use crate::session_list::SessionListContent;

/// The statusline data the renderer draws, re-exported from the keymap crate
/// that produces it: `koshi_config::hints`.
pub use koshi_config::hints::{HintBinding, KeymapHints};

/// One frozen frame: the full read-only view the renderer draws from.
///
/// The renderer joins [`pane_snapshots`](Self::pane_snapshots) to the
/// [`PaneSlot`]s of [`session_snapshot`](Self::session_snapshot)'s active tab
/// and of each of its [`FloatingPaneSlot`]s by [`PaneId`]: a slot says where a
/// pane sits, and its [`PaneSnapshot`] says what is inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderSnapshot {
    /// The session being viewed: its identity, active tab, tab list, and the
    /// floating panes the viewing client shows.
    pub session_snapshot: SessionSnapshot,
    /// Per-pane content (grid, cursor, title): one entry per pane slot in the
    /// active tab and one per pane slot of each floating pane slot, matched to
    /// its slot by [`PaneId`].
    pub pane_snapshots: Vec<PaneSnapshot>,
    /// The viewing client's own state (viewport, focus, lock mode).
    pub client_snapshot: ClientSnapshot,
    /// The pane placement preview of the viewing client's placement target
    /// ([`PlacementPreview`]), or `None` while the client names no target.
    /// Frames built from the same preview share one value: a preview the
    /// session built again with no change keeps its `Arc`.
    pub placement_preview: Option<Arc<PlacementPreview>>,
}

/// The pane placement preview of one placement target: a source pane and the
/// destination tab it may move to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementPreview {
    /// The layouts the target's source pane and destination tab have now.
    Available(Box<PlacementSnapshot>),
    /// The session holds the target's source pane in no tab and among no
    /// floating panes, or holds no tab with its destination tab id.
    Unavailable {
        /// The source pane of the target.
        source_pane_id: PaneId,
        /// The destination tab of the target.
        destination_tab_id: TabId,
    },
}

impl PlacementPreview {
    /// The target's source pane and destination tab, as
    /// `(source_pane_id, destination_tab_id)`.
    #[must_use]
    pub fn get_placement_target(&self) -> (PaneId, TabId) {
        match self {
            PlacementPreview::Available(placement_snapshot) => (
                placement_snapshot.source_pane_id,
                placement_snapshot.destination_tab_id,
            ),
            PlacementPreview::Unavailable {
                source_pane_id,
                destination_tab_id,
            } => (*source_pane_id, *destination_tab_id),
        }
    }

    /// The layouts of an available preview, or `None` for an unavailable one.
    #[must_use]
    pub fn find_placement_snapshot(&self) -> Option<&PlacementSnapshot> {
        match self {
            PlacementPreview::Available(placement_snapshot) => Some(placement_snapshot),
            PlacementPreview::Unavailable { .. } => None,
        }
    }
}

/// The layouts one client's pane placement preview is built from. The panes'
/// content travels in the frame's own [`PaneSnapshot`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementSnapshot {
    /// The pane being placed.
    pub source_pane_id: PaneId,
    /// Where `source_pane_id` sits: the tab whose layout holds it, or
    /// [`PlacementSource::Floating`].
    pub source: PlacementSource,
    /// The tab the pane may move to.
    pub destination_tab_id: TabId,
    /// The destination tab's tree and solved layout. `None` exactly when the
    /// destination is the tab of a [`PlacementSource::Tiled`] source.
    pub destination_tab_snapshot: Option<PlacementTabSnapshot>,
    /// The shared sizing inputs used by the solver.
    pub pane_sizing: PaneSizing,
    /// The tab sizes the session checks and solves a split or a stack at, and
    /// any placement within the source pane's own tab or of a floating source
    /// pane.
    pub insertion_tab_sizes: PlacementTabSizes,
    /// The tab sizes of a swap with each destination pane, in the destination
    /// tree's leaf order, when the source pane is tiled in another tab than
    /// the destination. Empty otherwise.
    pub swap_tab_sizes: Vec<SwapTabSizes>,
}

/// Where the source pane of a placement preview sits before the placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementSource {
    /// A leaf of this tab's layout: the source tab's tree and solved layout.
    Tiled(Box<PlacementTabSnapshot>),
    /// A floating pane.
    Floating,
}

impl PlacementSnapshot {
    /// The tab snapshot whose layout holds the source pane, or `None` when the
    /// source pane floats.
    #[must_use]
    pub fn find_source_tab_snapshot(&self) -> Option<&PlacementTabSnapshot> {
        match &self.source {
            PlacementSource::Tiled(source_tab_snapshot) => Some(source_tab_snapshot),
            PlacementSource::Floating => None,
        }
    }

    /// The tab the preview shows: the source tab snapshot when the destination
    /// is the source pane's tab, else the destination tab snapshot. `None` for
    /// another tab with no destination snapshot.
    #[must_use]
    pub fn find_displayed_tab_snapshot(&self) -> Option<&PlacementTabSnapshot> {
        match self.find_source_tab_snapshot() {
            Some(source_tab_snapshot)
                if source_tab_snapshot.tab_snapshot.tab_id == self.destination_tab_id =>
            {
                Some(source_tab_snapshot)
            }
            _ => self.destination_tab_snapshot.as_ref(),
        }
    }
}

/// Text drawn inside one softened pane during placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePlacementMessage {
    /// The sentence shown when the area has room for it.
    pub full_text: String,
    /// The short sentence shown in a narrow area.
    pub compact_text: &'static str,
    /// The second line shown when the area has room for it.
    pub detail_text: Option<String>,
}

/// One viewer's visual explanation of a pane placement proposal or confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePlacementPresentation {
    /// The pane the viewer is moving.
    pub source_pane_id: PaneId,
    /// Panes in the selected destination span, excluding the source pane.
    pub target_pane_ids: Vec<PaneId>,
    /// The moving pane's message, shown in uncovered visible content when no
    /// stack header for this pane is displayed.
    pub source_message: PanePlacementMessage,
    /// The destination message, shown in one affected pane's uncovered visible
    /// content when an area is available.
    pub target_message: Option<PanePlacementMessage>,
}

impl PanePlacementPresentation {
    /// Whether the pane is the moving pane or belongs to the destination span.
    #[must_use]
    pub fn is_pane_affected(&self, pane_id: PaneId) -> bool {
        pane_id == self.source_pane_id || self.target_pane_ids.contains(&pane_id)
    }
}

/// One source or destination tab in a placement preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementTabSnapshot {
    /// The tab's unsolved layout tree, each stack at its shared active member.
    pub layout_tree: LayoutNode,
    /// The requesting client's focus history in the tab, newest first, with
    /// only panes of `layout_tree`. Each stack of `tab_snapshot` shows the
    /// member this history gives ([`LayoutNode::build_shown_layout_tree`]).
    pub focus_history: Vec<PaneId>,
    /// The solved tab layout.
    pub tab_snapshot: TabSnapshot,
}

impl RenderSnapshot {
    /// Borrow the server-provided parts of this frame that say where things
    /// sit, with `viewer_chrome` supplying what the session does not hold. The client
    /// adds its committed region solve when it builds a [`MouseFrame`].
    #[must_use]
    pub fn build_frame_layout(&self, viewer_chrome: ViewerChrome) -> FrameLayout<'_> {
        FrameLayout {
            session_snapshot: &self.session_snapshot,
            client_snapshot: &self.client_snapshot,
            viewer_chrome: Arc::new(viewer_chrome),
            committed_regions: None,
        }
    }

    /// Borrow this frame as the client paints it: [`Self::build_frame_layout`]
    /// with `committed_regions`, the region solve the paint places the
    /// tabline, the statusline and the pane area with.
    #[must_use]
    pub fn build_painted_frame_layout<'a>(
        &'a self,
        viewer_chrome: ViewerChrome,
        committed_regions: &'a CommittedRegions,
    ) -> FrameLayout<'a> {
        FrameLayout {
            committed_regions: Some(committed_regions),
            ..self.build_frame_layout(viewer_chrome)
        }
    }

    /// The content snapshot of the pane `pane_id` in this frame, or `None`
    /// when the frame carries no content for it.
    #[must_use]
    pub fn find_pane_snapshot(&self, pane_id: PaneId) -> Option<&PaneSnapshot> {
        self.pane_snapshots
            .iter()
            .find(|pane_snapshot| pane_snapshot.pane_id == pane_id)
    }
}

/// The region geometry that was committed with one painted frame.
///
/// `viewport_size` is the client-local terminal size used to solve the
/// `solved_regions`. `region_input_revision` changes when the region inputs
/// change. The renderer and mouse path read the same value from the last
/// painted frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedRegions {
    /// The client viewport used for this solve.
    pub viewport_size: Size,
    /// The ordered region rectangles and the pane rectangle left by them.
    pub solved_regions: SolvedRegions,
    /// The region-input revision that produced this solve.
    pub region_input_revision: u64,
}

impl CommittedRegions {
    /// Build a committed region value from an exact solve and its input revision.
    #[must_use]
    pub fn from_solved_regions(
        viewport_size: Size,
        solved_regions: SolvedRegions,
        region_input_revision: u64,
    ) -> Self {
        Self {
            viewport_size,
            solved_regions,
            region_input_revision,
        }
    }

    /// Build a committed region value whose solve is the compiled-in tabline
    /// and statusline solve for `viewport_size`, tagged with
    /// `region_input_revision`.
    #[must_use]
    pub fn build_core(viewport_size: Size, region_input_revision: u64) -> Self {
        Self::from_solved_regions(
            viewport_size,
            solve_core_regions(viewport_size),
            region_input_revision,
        )
    }
}

/// One item on a subscriber's queue: a pane that began or stopped waiting for
/// a person, a pane that closed, the end of the session, the frame composed
/// for the subscriber's client, a fresh frame that resyncs a subscriber whose queue overflowed, one post the
/// session's notification queue took, the answers to one round of mouse
/// actions, a wake-up for the bytes that wait for the subscriber's own
/// terminal, the session its client moves to, a command from the
/// subscriber's client that the session rejected, or a viewer-local action
/// the session asks the subscriber's client to run.
///
/// All of them ride the same queue in order: a subscriber that missed events
/// reads the backlog it already had, then the frame, then live events again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// A pane began to wait for a person, or the reason it waits changed.
    PaneAttentionRaised(PaneAttentionRaised),
    /// A pane stopped waiting for a person.
    PaneAttentionCleared(PaneAttentionCleared),
    /// A pane closed: the session holds it no more.
    PaneRemoved(PaneRemoved),
    /// The session is over. The client's writing thread writes it as the
    /// stream's last frame, then stops.
    Quit,
    /// The session server is replacing its own process image. The client's
    /// writing thread writes it as the stream's last frame, then stops.
    Restarting,
    /// The frame the session composed for the subscriber's client, to be drawn
    /// whole.
    Frame(Box<RenderSnapshot>),
    /// A frame the subscriber resumes from, with the report of what it missed.
    Snapshot {
        /// The state the subscriber picks up from, replacing the events it did
        /// not receive.
        render_snapshot: Box<RenderSnapshot>,
        /// Which subscriber lagged, how many events were dropped, and their
        /// class.
        lag_report: SubscriberLagged,
        /// The session's notification queue as it stands.
        notification_queue: Box<NotificationQueue>,
        /// Every pane the session holds, in pane id order, each with whether
        /// it waits for a person.
        held_panes: Vec<HeldPane>,
        /// The rejections of the subscriber's commands held since it paused,
        /// oldest first, each run of equal rejections in a row as one
        /// [`HeldCommandRejection`].
        held_command_rejections: Vec<HeldCommandRejection>,
        /// How many runs of held rejections were dropped for room, oldest
        /// first.
        dropped_command_rejection_count: u64,
        /// Every pane download offered to the subscriber's client that has
        /// not ended, in download id order.
        download_offers: Vec<DownloadOfferDelivery>,
        /// The whole set of pane listening ports the subscriber's client
        /// may receive automatic forwards of, in port order, when the
        /// session holds one for this client; `None` when it holds none.
        pane_listening_ports: Option<Vec<koshi_core::forward::PaneListeningPort>>,
        /// Every request of a pane command that waits for the answer of the
        /// subscriber's client, in [`ViewerRequest`](koshi_ipc::event::ViewerRequest)
        /// order.
        waiting_viewer_requests: Vec<koshi_ipc::event::ViewerRequest>,
    },
    /// One post the session's notification queue took, for every subscriber.
    NotificationPosted {
        /// The queue's revision after the post.
        revision: u64,
        /// The entry the post added, or the newest entry the post merged into.
        posted_entry: Box<NotificationEntry>,
    },
    /// What one round of mouse actions did, for the client that asked for the
    /// round.
    MouseAnswer {
        /// The `request_id` of the round being answered.
        request_id: u64,
        /// One entry per action in the round that had something to report, in
        /// the order those actions ran. Empty when the round had nothing to
        /// say.
        mouse_answers: Vec<koshi_core::mouse::MouseAnswer>,
    },
    /// Bytes for the terminal the subscriber's client runs in wait beside the
    /// queue, and the thread that writes the client's connection writes them
    /// verbatim. This item carries none of them: it wakes that thread.
    HostWrite,
    /// The session the subscriber's client leaves this one for.
    SwitchTo {
        /// Where the client goes.
        target: koshi_core::command::SwitchTarget,
        /// The pane whose program asked for the move, or `None` for a move
        /// that no pane asked for.
        pane_id: Option<PaneId>,
    },
    /// The session rejected a command from the subscriber's key binding, a
    /// pane placement its client confirmed, or a floating pane move from its
    /// client's mouse round.
    CommandRejected {
        /// The rejected command.
        command_id: CommandId,
        /// The action the client's key fired, or `None` when no key fired the
        /// command.
        fired_action: Option<ActionReference>,
        /// Why the session rejected the command.
        reject_reason: RejectReason,
        /// The session's hint for resolving the rejection, or `None`.
        help: Option<String>,
    },
    /// Run one viewer-local action in the subscriber's client and answer
    /// under `client_action_request_id`.
    ClientActionRequested {
        /// The number the client's answer carries.
        client_action_request_id: u64,
        /// The action to run, such as `core:toggle-notification-center`.
        action_reference: ActionReference,
    },
    /// Offer the subscriber's client the files of one pane download.
    DownloadOffered(DownloadOfferDelivery),
    /// The offer whose id holds `download_id_bytes` ended before the
    /// subscriber's client saved it.
    DownloadOfferWithdrawn {
        /// The 32 bytes of the offer's id.
        download_id_bytes: [u8; 32],
    },
    /// Start one forward in the subscriber's client and answer under
    /// `forward_start_request_id`.
    ForwardStartRequested {
        /// The number the client's answer carries.
        forward_start_request_id: u64,
        /// The pane the request came from.
        pane_id: koshi_core::ids::PaneId,
        /// Which machine listens.
        direction: koshi_core::forward::ForwardDirection,
        /// The listen end to start.
        listen_end: koshi_core::forward::ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: koshi_core::forward::ForwardConnectEnd,
    },
    /// The whole set of TCP ports pane programs listen on, in port order,
    /// for a subscriber whose client may receive automatic forwards.
    PaneListeningPortsChanged(Vec<koshi_core::forward::PaneListeningPort>),
    /// Ask the subscriber's client to open viewer targets and answer under
    /// `open_on_viewer_request_id`.
    OpenOnViewerRequested {
        /// The number the client's answer carries.
        open_on_viewer_request_id: u64,
        /// The pane the request came from.
        pane_id: koshi_core::ids::PaneId,
        /// The ordered targets to open.
        targets: Vec<koshi_ipc::protocol::ViewerOpenTarget>,
        /// How the viewer opens them.
        options: koshi_ipc::protocol::ViewerOpenOptions,
    },
    /// The answer to the subscriber's client's link lookup `request_id`.
    PaneLinkFound {
        /// The `request_id` of the answered request.
        request_id: u64,
        /// What the requested cell names.
        pane_link: koshi_ipc::protocol::PaneLink,
    },
    /// Ask the subscriber's client to read its clipboard and answer under
    /// `clipboard_read_request_id`.
    ClipboardReadRequested {
        /// The number the client's answer carries.
        clipboard_read_request_id: u64,
        /// The pane the request came from.
        pane_id: koshi_core::ids::PaneId,
    },
    /// Ask the subscriber's client to carry its local socket named
    /// `variable_name` for the pane's program.
    ViewerSocketRequested {
        /// The number the client's answer carries.
        viewer_socket_request_id: u64,
        /// The pane whose process opened the socket.
        pane_id: koshi_core::ids::PaneId,
        /// The environment variable naming the socket.
        variable_name: String,
    },
    /// Take the question about `viewer_request` away from the subscriber's
    /// client: the pane command that made it ended.
    ViewerRequestWithdrawn {
        /// The request that waits for no answer.
        viewer_request: koshi_ipc::event::ViewerRequest,
    },
    /// One frame of a viewer socket stream.
    ViewerSocketFrame {
        /// The viewer socket request the frame belongs to.
        viewer_socket_request_id: u64,
        /// The frame payload.
        frame: koshi_ipc::viewer_socket_stream::ViewerSocketFrame,
    },
}

/// One pane download offered to a subscriber's client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOfferDelivery {
    /// The 32 bytes of the offer's id.
    pub download_id_bytes: [u8; 32],
    /// What the offer holds.
    pub offer_summary: DownloadOfferSummary,
}

/// The viewer-owned frame state: which pane the pointer is over, which pane
/// shows its placement handle and whether the pointer rests on that handle,
/// which input mode owns the keymap, where the tab strip is scrolled, whether
/// the viewer holds a link to its session, where it draws a floating pane it
/// is moving, its floating pane tray, its notification center, its toast and
/// its tabline notification button. While pane placement is shown,
/// including while a confirmation waits, the viewer clears the pointer and
/// handle fields before hit-testing and painting, and the renderer ignores the
/// pointer field: hovering `pane-123` leaves its border color unchanged.
///
/// These values belong to one viewer. None is stored on the session or carried
/// in a snapshot; the viewer hands them in when it hit-tests a frame and again
/// when it paints one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewerChrome {
    /// The tiled panes drawn over every other tiled pane, or empty. A raised
    /// pane covers the border, the content, the images, the cursor markers and
    /// the hardware cursor of a tiled pane that is not raised.
    pub raised_pane_ids: Vec<PaneId>,
    /// The pane the viewer's pointer is over, or `None` over koshi's own chrome.
    /// The renderer draws an unfocused pane under the pointer in the hover color
    /// outside pane placement mode; the focused pane keeps its focus color.
    pub hovered_pane_id: Option<PaneId>,
    /// The client chip, `+N` mark or chrome button the viewer's pointer is
    /// over, or `None` over none of them. The renderer opens the tooltip at
    /// it.
    pub tooltip_hover: Option<TooltipHover>,
    /// The placement handle hover this frame shows, as
    /// [`find_shown_placement_handle_hover`] gives it, or `None`. Hit-testing
    /// and painting read it as it is.
    pub placement_handle_hover: Option<PlacementHandleHover>,
    /// The effective input mode for the viewer's keymap and mode tag. `None`
    /// lets generic frame consumers use the mode carried by the session frame.
    pub active_input_mode: Option<LockMode>,
    /// Whether pane placement suppresses hover styling for this painted frame.
    pub is_pane_placement_visible: bool,
    /// The pane being placed, used for border styling before the preview treatment.
    pub placement_source_pane_id: Option<PaneId>,
    /// Where the viewer's tab strip is scrolled: `None` follows the active tab —
    /// the strip always reveals it — while `Some(i)` peeks from tab index `i`
    /// without changing focus. The renderer windows the tab list from this and
    /// clamps an index past the last tab.
    pub tabline_offset: Option<usize>,
    /// Whether the viewer holds a link to its session, and how it is getting
    /// one back when it does not. The tabline draws
    /// `RECONNECTING (attempt 4, retry in 8s)` from a
    /// `Redialing(Reconnecting { attempt: 4, retry_in_seconds: Some(8) })`,
    /// and `RECONNECTING (attempt 4, dialing)` from a
    /// `Redialing(Reconnecting { attempt: 4, retry_in_seconds: None })`.
    pub link_status: LinkStatus,
    /// The link tag the tabline draws while `link_status` is
    /// [`LinkStatus::Linked`], or `None` for no tag. The tabline ignores it
    /// under any other `link_status`.
    pub linked_tag: Option<LinkedTag>,
    /// The server on another machine that runs the session, as the tabline
    /// names it before the session name: `desk`. `None` for a session on the
    /// viewer's machine.
    pub server_label: Option<Arc<str>>,
    /// The floating pane this viewer is moving, drawn and hit-tested at the
    /// draft's top-left cell, moved inside the pane area, instead of the cell
    /// the frame places it at. A pinned pane stays at the frame's cell. `None`
    /// while no move is under way.
    pub floating_pane_move_draft: Option<FloatingPaneMoveDraft>,
    /// The viewer's open floating pane tray, drawn under the tabline's tray
    /// button and hit-tested over the floating panes. `None` while the tray
    /// is closed.
    pub floating_pane_tray: Option<FloatingPaneTray>,
    /// The viewer's notification center, drawn on the right side of the pane
    /// area under the tray and hit-tested after it, while it is open and
    /// while it slides out. `None` while the center is closed.
    pub notification_center: Option<NotificationCenter>,
    /// The viewer's session list, drawn over the panes and hit-tested before
    /// them. `None` while the list is closed.
    pub session_list: Option<Arc<SessionListContent>>,
    /// The tabline's notification button `●` and the unread count it shows.
    pub notification_button: NotificationButton,
    /// The viewer's toast as this frame draws it, over every other part of
    /// the pane area. `None` while no toast shows.
    pub notification_toast: Option<NotificationToast>,
    /// The viewer's prompt card, drawn at the bottom of the pane area
    /// over the toast and the panes, and hit-tested before the toast. `None`
    /// while no card shows.
    pub prompt_card: Option<PromptCard>,
    /// The viewer's keybinding hint popup, drawn over every other surface and
    /// hit-tested before every other region. `None` while the popup is
    /// closed.
    pub keybinding_hint_popup: Option<KeybindingHintPopup>,
}

impl ViewerChrome {
    /// Whether a frame painted with this chrome, whose active tab has the
    /// layout `active_tab_layout_area`, draws `floating_pane_slot`. No slot is
    /// drawn while `active_tab_layout_area.is_every_pane_suppressed` is
    /// `true`. While `is_pane_placement_visible` is `true`, the only slot
    /// drawn is the one whose tree holds `placement_source_pane_id`, and only
    /// while `active_tab_layout_area` holds no slot of that pane. Otherwise
    /// every slot is drawn.
    ///
    /// Example: in pane placement mode for the tiled pane 1, a floating pane
    /// that holds pane 2 is not drawn.
    #[must_use]
    pub fn is_floating_pane_slot_drawn(
        &self,
        active_tab_layout_area: &LayoutAreaSnapshot,
        floating_pane_slot: &FloatingPaneSlot,
    ) -> bool {
        if active_tab_layout_area.is_every_pane_suppressed {
            return false;
        }
        if !self.is_pane_placement_visible {
            return true;
        }
        self.placement_source_pane_id
            .is_some_and(|placement_source_pane_id| {
                floating_pane_slot
                    .layout_area
                    .has_pane(placement_source_pane_id)
                    && !active_tab_layout_area.has_pane(placement_source_pane_id)
            })
    }
}

/// One viewer's notification center as one frame draws it: where its body
/// is scrolled, the card its keys act on, and how far it has slid in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationCenter {
    /// The body row drawn on the center's first body row, counted from `0`,
    /// the first row of the newest entry's card. `3` draws the body from its
    /// fourth row.
    pub scroll_row_offset: usize,
    /// The entry whose card the center's keys act on, drawn with the hover
    /// border. `None` while no card is selected.
    pub selected_notification_id: Option<NotificationId>,
    /// Whether a clear removes anything: the center lists an entry that asks
    /// no question, or counts a dropped one.
    pub has_clearable_entries: bool,
    /// Whether `core:undo-notification-clear` has a clear to undo.
    pub has_cleared_entries: bool,
    /// How much of the center's width lies past the pane area's right edge,
    /// in thousandths: `0` in place, `1000` fully past the edge, and `500`
    /// half past it.
    pub hidden_per_mille: u16,
}

/// One viewer's open keybinding hint popup as one frame draws it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeybindingHintPopup {
    /// The content row drawn on the popup's first body row, counted from `0`.
    /// `3` draws the content from its fourth row.
    pub first_shown_row_index: usize,
    /// The cells the popup's content takes
    /// ([`KeybindingHintPopupContent::get_content_size`](crate::keybinding_hint_popup::KeybindingHintPopupContent::get_content_size)).
    /// The popup fits it
    /// ([`find_keybinding_hint_popup_layout`](crate::keybinding_hint_popup::find_keybinding_hint_popup_layout)).
    pub content_size: Size,
}

/// The tabline's notification button: ` ● ` while the viewer's notification
/// center holds no unread entry, and ` ●3 ` with 3 unread entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NotificationButton {
    /// How many entries arrived since the viewer last opened its notification
    /// center.
    pub unread_entry_count: usize,
}

/// One viewer's toast as one frame draws it: its corner, its height and how
/// far it has slid in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationToast {
    /// The corner of the pane area the toast sits in.
    pub toast_position: ToastPosition,
    /// The rows of text under the toast's header row, from `0` to
    /// [`MAX_QUESTION_TOAST_TEXT_ROW_COUNT`](crate::notification::MAX_QUESTION_TOAST_TEXT_ROW_COUNT)
    /// for a question and to
    /// [`MAX_TOAST_TEXT_ROW_COUNT`](crate::notification::MAX_TOAST_TEXT_ROW_COUNT)
    /// otherwise.
    pub text_row_count: u16,
    /// Whether the toast's text wraps to more rows than `text_row_count`.
    pub has_more_text_rows: bool,
    /// How much of the toast's width lies past its side edge, in thousandths:
    /// `0` in place, `1000` fully past the edge, and `500` half past it.
    pub hidden_per_mille: u16,
    /// What the toast holds besides its title and its close control, or
    /// `None` for nothing.
    pub toast_control: Option<crate::notification::ToastControl>,
}

/// One viewer's open floating pane tray: the tile its keys act on, and the
/// tile under its pointer.
///
/// A tile index counts the tray's slots from `0`. Tile `i` shows the session's
/// floating pane `i` ([`floating_panes`](SessionSnapshot::floating_panes)),
/// and the tile right after the last floating pane is the `+ new` tile: with
/// two floating panes, tile `2` is `+ new`. The viewer keeps both indexes
/// below [`compute_tray_tile_count`](crate::floating_pane_tray::compute_tray_tile_count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatingPaneTray {
    /// The tile that `core:activate-selected-tray-tile` acts on, drawn with the
    /// hover border.
    pub selected_tile_index: usize,
    /// The tile under the viewer's pointer, or `None` off every tile. The
    /// tray's header shows this tile's title, and the selected tile's title
    /// while it is `None`.
    pub hovered_tile_index: Option<usize>,
}

/// The placement handle hover a viewer shows for `pointer_hover`, the handle or
/// tiled top border its pointer rests on: `pointer_hover` while a left press on
/// that handle starts a drag of its pane, and `None` otherwise.
/// `active_input_mode` is the mode that owns the viewer's keyboard.
/// `is_floating_pane_move_waiting` is `true` while a floating pane move that
/// the viewer sent waits for the session's answer.
///
/// - While `is_pane_placement_visible` is `true`, or `link_status` is not
///   [`Linked`](LinkStatus::Linked), it is `None`.
/// - A [`TiledTopBorder`](PlacementHandleHover::TiledTopBorder) or
///   [`TiledHandle`](PlacementHandleHover::TiledHandle) hover shows in
///   `Normal`, `Locked`, `PaneMoveChoice`, `FloatingPaneTray` and
///   `NotificationCenter`.
/// - A [`FloatingHandle`](PlacementHandleHover::FloatingHandle) hover of an
///   unpinned pane shows in `Normal`, `Locked`, `PaneMoveChoice`,
///   `FloatingPaneMove`, `FloatingPaneTray` and `NotificationCenter` while
///   `is_floating_pane_move_waiting` is `false`.
/// - No hover shows in `PanePlacement`, `FileUploadQuestion`,
///   `FileUploadProgress`, `SendEnterQuestion` and `KeybindingHintPopup`.
///
/// `TiledTopBorder { pane_id: pane-123 }` gives itself in `Normal` and `None`
/// in `FloatingPaneMove`.
#[must_use]
pub fn find_shown_placement_handle_hover(
    pointer_hover: Option<PlacementHandleHover>,
    active_input_mode: LockMode,
    link_status: LinkStatus,
    is_pane_placement_visible: bool,
    is_floating_pane_move_waiting: bool,
) -> Option<PlacementHandleHover> {
    let placement_handle_hover = pointer_hover?;
    if is_pane_placement_visible || link_status != LinkStatus::Linked {
        return None;
    }
    let is_drag_started_by_press = match placement_handle_hover {
        PlacementHandleHover::TiledTopBorder { .. } | PlacementHandleHover::TiledHandle { .. } => {
            match active_input_mode {
                LockMode::Normal
                | LockMode::Locked
                | LockMode::PaneMoveChoice
                | LockMode::FloatingPaneTray
                | LockMode::NotificationCenter => true,
                LockMode::SessionList
                | LockMode::PanePlacement
                | LockMode::FloatingPaneMove
                | LockMode::FileUploadQuestion
                | LockMode::FileUploadProgress
                | LockMode::SendEnterQuestion
                | LockMode::KeybindingHintPopup => false,
            }
        }
        PlacementHandleHover::FloatingHandle { is_pinned, .. } => match active_input_mode {
            LockMode::Normal
            | LockMode::Locked
            | LockMode::PaneMoveChoice
            | LockMode::FloatingPaneMove
            | LockMode::FloatingPaneTray
            | LockMode::NotificationCenter => !is_pinned && !is_floating_pane_move_waiting,
            LockMode::SessionList
            | LockMode::PanePlacement
            | LockMode::FileUploadQuestion
            | LockMode::FileUploadProgress
            | LockMode::SendEnterQuestion
            | LockMode::KeybindingHintPopup => false,
        },
    };
    is_drag_started_by_press.then_some(placement_handle_hover)
}

/// Where a viewer's pointer rests on one pane's placement handle. A tiled pane
/// draws its handle `⠿⠿⠿` under both tiled variants. Only
/// [`TiledHandle`](PlacementHandleHover::TiledHandle) and
/// [`FloatingHandle`](PlacementHandleHover::FloatingHandle) give the pane the
/// placement hover outline and tint.
///
/// The pointer on column `10` of tiled `pane-123`'s top border is
/// `TiledTopBorder { pane_id: pane-123 }`, and on column `2` it is
/// `TiledHandle { pane_id: pane-123 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementHandleHover {
    /// The pointer rests on a tiled pane's top border, between its corners and
    /// off its handle cells.
    TiledTopBorder {
        /// The tiled pane whose top border the pointer rests on.
        pane_id: PaneId,
    },
    /// The pointer rests on a tiled pane's handle cells `⠿⠿⠿`.
    TiledHandle {
        /// The tiled pane whose handle the pointer rests on.
        pane_id: PaneId,
    },
    /// The pointer rests on a floating pane's grab handle `⣿⣿`.
    FloatingHandle {
        /// The floating pane whose grab handle the pointer rests on.
        floating_pane_id: FloatingPaneId,
        /// Whether the frame the pointer moved over drew the pane pinned.
        is_pinned: bool,
    },
}

/// Whether a viewer holds a link to its session, and how it is getting one back
/// when it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkStatus {
    /// The viewer's requests reach the session, and its frames arrive.
    #[default]
    Linked,
    /// The session is replacing its own process image, and the viewer waits
    /// to join its new image. The tabline draws no tag.
    AwaitingRestartedSession,
    /// The link to a session on a server dropped, and the viewer dials that
    /// server again. The tabline draws the tag this value describes.
    Redialing(Reconnecting),
}

/// The link tag of a viewer that holds its link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedTag {
    /// The viewer joined its session again after a redial, drawn as
    /// `RECONNECTED`.
    Reconnected,
    /// Input or a link check waits for an answer of the session, drawn as
    /// `no answer for 5s`.
    NoAnswer {
        /// How many whole seconds it waits: `5` or more.
        waited_seconds: u32,
    },
}

/// A floating pane this viewer draws at a cell of its own choosing, before the
/// session places it there.
///
/// The frame's slot for `floating_pane_id` keeps its size and pin state; only its
/// top-left cell becomes `top_left_cell`, moved left and up until the slot lies
/// inside the pane area ([`FrameLayout::list_drawn_floating_pane_slots`]). In
/// a `120x38` pane area, a slot at `(24, 8)` `72x22` with a draft at `(29, 8)`
/// draws at `(29, 8)` `72x22`, its content at `(30, 11)`. A pinned slot keeps
/// the cell the frame places it at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatingPaneMoveDraft {
    /// The floating pane being moved.
    pub floating_pane_id: FloatingPaneId,
    /// The pane's top-left cell that the viewer asks for, counted from the
    /// viewer's pane-area origin. It may lie past the pane area.
    pub top_left_cell: Point,
}

/// How far a viewer that dials its server again has got: which dial runs or
/// comes next, and how many seconds are left before it goes out.
///
/// The viewer replaces this each time the whole seconds left change, so the
/// tag it draws counts down: `retry_in_seconds` `Some(3)`, then `Some(2)`, then
/// `Some(1)`, then `None` while the dial runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconnecting {
    /// Which dial runs or comes next, counting from 1. Drawn as the
    /// `attempt 4` part of `RECONNECTING (attempt 4, retry in 8s)`.
    pub attempt: u32,
    /// Whole seconds left before that dial goes out, rounded up, drawn as the
    /// `retry in 8s` part of `RECONNECTING (attempt 4, retry in 8s)`. `None`
    /// while the dial runs, drawn as the `dialing` part of
    /// `RECONNECTING (attempt 4, dialing)`.
    pub retry_in_seconds: Option<u32>,
}

/// Where a frame's surfaces sit, borrowed: the session with its solved active
/// tab, the viewing client, the viewer's own chrome state, and an optional
/// client-side region commit. Carries no pane content and no colors.
///
/// Hit-testing reads the session, client, viewer, and committed region solve
/// from this value. `FrameLayout::get_tabline_inputs` returns the session
/// name, tabs, lock mode, mouse-selection state, reconnect state, and tab
/// offset used by the tabline solve. Hit-testing and tabline solving use cell
/// coordinates. This value has no theme; renderers apply colors when they draw
/// cells.
///
/// A caller that already holds a [`RenderSnapshot`] borrows one out of it with
/// [`RenderSnapshot::build_frame_layout`], which leaves the committed region
/// solve unset, and hit-testing then works from the built-in geometry. A [`MouseFrame`]
/// fills the solve in with the one that placed the pane area when the frame was
/// painted, and the viewer chrome with the one painted with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameLayout<'a> {
    /// The session being viewed, including its solved active tab.
    pub session_snapshot: &'a SessionSnapshot,
    /// The viewing client's own state (viewport, focus, lock mode).
    pub client_snapshot: &'a ClientSnapshot,
    /// The viewer's own chrome: the hovered pane, the marked placement handle,
    /// the input mode, the pane placement preview, the tab strip's scroll, the
    /// reconnect state, the floating pane move draft, and the floating pane
    /// tray.
    pub viewer_chrome: Arc<ViewerChrome>,
    /// The region solve committed with the painted frame. `None` leaves
    /// hit-testing on the built-in geometry: the pane area is the whole area,
    /// the tabline its top row, the statusline its bottom row.
    pub(crate) committed_regions: Option<&'a CommittedRegions>,
}

impl<'a> FrameLayout<'a> {
    /// Borrow the tab-row facts from this frame without carrying pane data.
    ///
    /// A frame named `work` with tabs `shell` and `logs` yields those names and
    /// their tab state, but it does not yield a pane slot or terminal grid.
    /// The lock mode is the viewer's `active_input_mode` when one is set, and
    /// the client's `lock_mode` otherwise. The tray button is highlighted while
    /// the lock mode is `FloatingPaneTray`. The client chips come from the
    /// client's `color_index` and the session's `peers`.
    #[must_use]
    pub(crate) fn get_tabline_inputs(&self) -> TablineInputs<'_> {
        TablineInputs {
            server_label: self.viewer_chrome.server_label.as_deref(),
            session_name: &self.session_snapshot.session_name,
            tabs_metadata: &self.session_snapshot.tabs_metadata,
            lock_mode: self
                .viewer_chrome
                .active_input_mode
                .unwrap_or(self.client_snapshot.lock_mode),
            is_mouse_selection_enabled: self.client_snapshot.is_mouse_selection_enabled,
            link_tag: match self.viewer_chrome.link_status {
                LinkStatus::Redialing(reconnecting) => Some(LinkTag::Reconnecting(reconnecting)),
                LinkStatus::Linked => self.viewer_chrome.linked_tag.map(LinkTag::Linked),
                LinkStatus::AwaitingRestartedSession => None,
            },
            tabline_offset: self.viewer_chrome.tabline_offset,
            notification_button: self.viewer_chrome.notification_button,
            viewer_color_index: self.client_snapshot.color_index,
            peers: &self.session_snapshot.peers,
        }
    }

    /// The floating panes this viewer draws in this frame, back to front:
    /// every slot in the session's
    /// [`floating_pane_slots`](SessionSnapshot::floating_pane_slots), each at
    /// its own outer rect. The unpinned slot of the floating pane
    /// `viewer_chrome.floating_pane_move_draft` names is drawn at the draft's
    /// top-left cell, moved left and up until it lies inside this frame's pane
    /// area ([`Rect::compute_moved_inside`]). While
    /// `viewer_chrome.is_pane_placement_visible` is `true`, the only slot is
    /// the one whose tree holds `viewer_chrome.placement_source_pane_id`, and
    /// only while the active tab holds no slot of that pane. None while the
    /// active tab's
    /// `is_every_pane_suppressed` is `true`: the frame shows
    /// `Terminal too small — enlarge window` instead.
    ///
    /// The pane area comes from `committed_regions`, or is the whole viewport
    /// when they are `None`. Example: a `72x22` slot with a draft at `(60, 20)`
    /// in a `120x38` pane area draws at `(48, 16)`.
    pub fn list_drawn_floating_pane_slots(
        &self,
    ) -> impl DoubleEndedIterator<Item = DrawnFloatingPaneSlot<'a>> + 'a {
        let frame_layout = self.clone();
        let active_tab_layout_area = &self.session_snapshot.active_tab_snapshot.layout_area;
        let filter_frame_layout = frame_layout.clone();
        frame_layout
            .session_snapshot
            .floating_pane_slots
            .iter()
            .filter(move |floating_pane_slot| {
                filter_frame_layout
                    .viewer_chrome
                    .is_floating_pane_slot_drawn(active_tab_layout_area, floating_pane_slot)
            })
            .map(move |floating_pane_slot| {
                let outer_rect = match frame_layout.viewer_chrome.floating_pane_move_draft.as_ref()
                {
                    Some(floating_pane_move_draft)
                        if floating_pane_move_draft.floating_pane_id
                            == floating_pane_slot.floating_pane_id
                            && !floating_pane_slot.is_pinned =>
                    {
                        let frame_pane_area = compute_frame_pane_area(
                            frame_layout.clone(),
                            compute_viewport_area(frame_layout.clone()),
                        );
                        Rect::from_origin_and_size(
                            floating_pane_move_draft.top_left_cell,
                            floating_pane_slot.outer_rect.size,
                        )
                        .compute_moved_inside(Size {
                            column_count: frame_pane_area.width,
                            row_count: frame_pane_area.height,
                        })
                    }
                    _ => floating_pane_slot.outer_rect,
                };
                DrawnFloatingPaneSlot {
                    floating_pane_slot,
                    outer_rect,
                }
            })
    }

    /// The floating pane `floating_pane_id`, as this frame draws it
    /// ([`list_drawn_floating_pane_slots`](Self::list_drawn_floating_pane_slots)),
    /// at its move draft's cell while one names it, or `None` when the frame
    /// draws no such floating pane.
    #[must_use]
    pub fn find_drawn_floating_pane_slot(
        &self,
        floating_pane_id: FloatingPaneId,
    ) -> Option<DrawnFloatingPaneSlot<'a>> {
        self.list_drawn_floating_pane_slots()
            .find(|drawn_floating_pane_slot| {
                drawn_floating_pane_slot.floating_pane_slot.floating_pane_id == floating_pane_id
            })
    }

    /// The floating pane whose tree holds `pane_id`, as
    /// [`find_drawn_floating_pane_slot`](Self::find_drawn_floating_pane_slot)
    /// draws it, or `None` when the frame draws no such floating pane. In
    /// `[vim | htop]`, `htop` gives the slot whether `vim` or `htop` takes the
    /// client's input.
    #[must_use]
    pub fn find_drawn_floating_pane_slot_by_pane_id(
        &self,
        pane_id: PaneId,
    ) -> Option<DrawnFloatingPaneSlot<'a>> {
        self.list_drawn_floating_pane_slots()
            .find(|drawn_floating_pane_slot| {
                drawn_floating_pane_slot
                    .floating_pane_slot
                    .layout_area
                    .has_pane(pane_id)
            })
    }
}

/// A painted frame cut down to what answering a mouse event reads: where the
/// surfaces sit, the committed region solve, the viewer chrome it was painted
/// with, the notification cards and the toast it drew, and the few per-pane
/// fields that say which line each pane's top row shows and where an event
/// over it goes.
///
/// It carries no cells, no cursor and no pane content titles, so a viewer
/// holding one between paints holds no pane's rows. The session's floating
/// pane list keeps the titles of the floating panes the viewer minimized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseFrame {
    /// The session being viewed, including its solved active tab.
    pub session_snapshot: SessionSnapshot,
    /// The viewing client's own state (viewport, focus, lock mode).
    pub client_snapshot: ClientSnapshot,
    /// One entry per pane the frame carried content for, matched to a
    /// [`PaneSlot`] or a [`FloatingPaneSlot`] by pane id.
    pub mouse_panes: Vec<MousePane>,
    /// The region solve and input revision that were painted with this frame.
    pub committed_regions: CommittedRegions,
    /// The viewer chrome that was painted with this frame: the hovered pane,
    /// the marked placement handle, the tab strip's scroll, the input mode and
    /// reconnect tags, the pane placement preview, the floating pane move
    /// draft, and the floating pane tray.
    pub viewer_chrome: ViewerChrome,
    /// The notification cards and the toast this frame drew.
    pub drawn_notifications: DrawnNotifications,
    /// The tabline layout and pane chip groups the next mouse event is placed
    /// against. Hover reads them instead of solving the chips again.
    pub client_chip_groups: crate::render::PaintedClientChipGroups,
}

/// The notification cards and the toast one painted frame drew, as a click on
/// that frame names them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrawnNotifications {
    /// The card each body row of the notification center drew, top first
    /// ([`NotificationCenterBodyRows::card_rows`](crate::notification::NotificationCenterBodyRows::card_rows)),
    /// shared with the rows the center keeps. Empty while the frame drew no
    /// center.
    pub center_card_rows: Arc<[Option<NotificationCardRow>]>,
    /// The number of the toast the frame drew: the count of toasts the
    /// viewer showed before it. `None` while the frame drew no toast.
    pub toast_number: Option<u64>,
}

impl MouseFrame {
    /// Borrow the parts of this painted frame that say where things sit, with
    /// the viewer chrome it was painted with.
    #[must_use]
    pub fn build_frame_layout(&self) -> FrameLayout<'_> {
        FrameLayout {
            session_snapshot: &self.session_snapshot,
            client_snapshot: &self.client_snapshot,
            viewer_chrome: Arc::new(self.viewer_chrome.clone()),
            committed_regions: Some(&self.committed_regions),
        }
    }

    /// Build a mouse frame from a borrowed render snapshot, the regions and
    /// chrome the next mouse event is placed against, the notification cards
    /// and the toast it drew, and the client chip groups the event reads.
    ///
    /// The mouse frame copies session, client, and per-pane input data. It does
    /// not copy pane grids.
    #[must_use]
    pub fn from_snapshot(
        render_snapshot: &RenderSnapshot,
        committed_regions: CommittedRegions,
        viewer_chrome: ViewerChrome,
        drawn_notifications: DrawnNotifications,
        client_chip_groups: crate::render::PaintedClientChipGroups,
    ) -> Self {
        Self {
            mouse_panes: render_snapshot
                .pane_snapshots
                .iter()
                .map(MousePane::from)
                .collect(),
            session_snapshot: render_snapshot.session_snapshot.clone(),
            client_snapshot: render_snapshot.client_snapshot.clone(),
            committed_regions,
            viewer_chrome,
            drawn_notifications,
            client_chip_groups,
        }
    }
}

/// One pane as a mouse event reads it: which pane, which line its top visible
/// row is, and what decides where a wheel tick over it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MousePane {
    /// The pane this entry describes, matched to a [`PaneSlot`] or a
    /// [`FloatingPaneSlot`] by id.
    pub pane_id: PaneId,
    /// The absolute line number of the pane's top visible row, copied from
    /// [`PaneSnapshot::view_top_row_index`].
    pub view_top_row_index: u64,
    /// Which mouse events the pane's program asked to be told about, copied
    /// from [`PaneSnapshot::mouse_tracking`].
    pub mouse_tracking: MouseTracking,
    /// Whether alternate-scroll mode (`?1007`) is on, copied from
    /// [`PaneSnapshot::is_alternate_scroll_enabled`].
    pub is_alternate_scroll_enabled: bool,
    /// Whether the pane is showing the alternate screen, copied from
    /// [`PaneSnapshot::is_on_alternate_screen`].
    pub is_on_alternate_screen: bool,
    /// Whether the viewing client has a highlight in the pane, copied from
    /// [`PaneSnapshot::has_selection`].
    pub has_selection: bool,
    /// The pane's whole grid size, copied from its
    /// [`terminal_grid_view`](PaneSnapshot::terminal_grid_view). `None` when
    /// the frame carried no grid for the pane.
    pub grid_size: Option<Size>,
}

impl From<&PaneSnapshot> for MousePane {
    fn from(pane_snapshot: &PaneSnapshot) -> Self {
        Self {
            pane_id: pane_snapshot.pane_id,
            view_top_row_index: pane_snapshot.view_top_row_index,
            mouse_tracking: pane_snapshot.mouse_tracking,
            is_alternate_scroll_enabled: pane_snapshot.is_alternate_scroll_enabled,
            is_on_alternate_screen: pane_snapshot.is_on_alternate_screen,
            has_selection: pane_snapshot.has_selection,
            grid_size: pane_snapshot.terminal_grid_view.as_ref().map(|grid_view| {
                let (row_count, column_count) = grid_view.get_view_dimensions();
                Size {
                    column_count,
                    row_count,
                }
            }),
        }
    }
}

/// The session-scoped part of a frame: identity plus the active tab, the
/// metadata needed to draw the tab bar, and the floating panes the viewing
/// client shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// The session's stable id.
    pub session_id: SessionId,
    /// The session's display name.
    pub session_name: String,
    /// The tab currently shown, solved and ready to draw.
    pub active_tab_snapshot: TabSnapshot,
    /// Lightweight entry per tab for the tab bar (index, name, active marker).
    pub tabs_metadata: Vec<TabMetadata>,
    /// The floating panes the viewing client shows, back to front: the pane
    /// shown longest first, the focused one last. Empty when the client has no
    /// floating viewport: it reports [`PaneArea::Starving`](koshi_core::geometry::PaneArea::Starving), or a pane area
    /// narrower than 5 columns or shorter than 6 rows.
    pub floating_pane_slots: Vec<FloatingPaneSlot>,
    /// Every floating pane of the session, in the order they were created,
    /// shown or minimized for the viewing client. With floats `a`,
    /// `b` and `c` made in that order and `b` minimized, it holds `Shown` `a`,
    /// `Minimized` `b` with `b`'s title, and `Shown` `c`.
    pub floating_panes: Vec<FloatingPane>,
    /// How many panes of the session wait for a person, the panes of its
    /// floating panes included. The statusline draws `2 waiting` for `2`, and
    /// nothing for `0`.
    pub waiting_pane_count: usize,
    /// Every other client attached to the session, in `color_index` order. A
    /// client the session restored after a restart is left out until it
    /// attaches again. Empty while the viewing client is the only one.
    pub peers: Vec<PeerSnapshot>,
}

/// One other client attached to the session the viewing client sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSnapshot {
    /// The other client's stable id.
    pub client_id: ClientId,
    /// The other client's index as the session assigned it, held by no other
    /// attached client.
    pub color_index: u32,
    /// The other client's label, at most
    /// [`MAX_CLIENT_LABEL_CELL_COUNT`](koshi_core::client::MAX_CLIENT_LABEL_CELL_COUNT)
    /// cells. Fixed at attach.
    pub label: String,
    /// Whether the other client runs on this machine, and under which account.
    pub origin: ClientOrigin,
    /// The pane the other client's keys reach: the pane it focuses, when its
    /// own solve gives that pane a content rect. `None` when its keys reach no
    /// pane: it focuses none, that pane is suppressed or hidden behind a pane
    /// it zoomed, or its viewer keeps its keys in a local input mode, such as
    /// the floating pane tray.
    pub typed_pane_id: Option<PaneId>,
    /// The other panes the other client's input reached while the viewing
    /// client's frames named another pane, or none, as its `typed_pane_id`,
    /// oldest first. A pane stays listed until 2 seconds after the last input that
    /// reached it, or after the time the session saw the connection's writing
    /// thread take a frame that lists it, whichever comes last. Empty
    /// when there is no such pane.
    pub recent_input_pane_ids: Vec<PaneId>,
}

impl SessionSnapshot {
    /// The index of the floating pane that `pane_id` takes the viewing
    /// client's input in, in the session's
    /// [`floating_panes`](Self::floating_panes), or `None` when `pane_id`
    /// takes the input of no floating pane. With floating panes `htop` and
    /// `logs`, `logs` gives `Some(1)`.
    #[must_use]
    pub fn find_floating_pane_index(&self, pane_id: PaneId) -> Option<usize> {
        self.floating_panes
            .iter()
            .position(|floating_pane| floating_pane.get_pane_id() == pane_id)
    }

    /// Whether `pane_id` takes the viewing client's input in one of the
    /// session's [`floating_panes`](Self::floating_panes), shown or minimized.
    #[must_use]
    pub fn is_floating_pane(&self, pane_id: PaneId) -> bool {
        self.find_floating_pane_index(pane_id).is_some()
    }

    /// Whether the floating pane `floating_pane_id` is one of the session's
    /// [`floating_panes`](Self::floating_panes) and the viewing client
    /// minimized it.
    #[must_use]
    pub fn is_floating_pane_minimized(&self, floating_pane_id: FloatingPaneId) -> bool {
        self.floating_panes.iter().any(|floating_pane| {
            floating_pane.get_floating_pane_id() == floating_pane_id && floating_pane.is_minimized()
        })
    }

    /// Whether the viewing client minimized every one of the session's
    /// [`floating_panes`](Self::floating_panes). `true` when the session
    /// holds no floating pane.
    #[must_use]
    pub fn is_every_floating_pane_minimized(&self) -> bool {
        self.floating_panes.iter().all(FloatingPane::is_minimized)
    }

    /// Whether this frame and `other_session_snapshot` list the same
    /// [`floating_panes`](Self::floating_panes) in the same order, each shown
    /// in both or minimized in both. Titles are not compared. `[a shown, b
    /// minimized]` against `[a shown, b shown]` → `false`; against `[a shown,
    /// b minimized]` with another title for `b` → `true`.
    #[must_use]
    pub fn has_same_floating_pane_visibility(
        &self,
        other_session_snapshot: &SessionSnapshot,
    ) -> bool {
        self.floating_panes.len() == other_session_snapshot.floating_panes.len()
            && self
                .floating_panes
                .iter()
                .zip(&other_session_snapshot.floating_panes)
                .all(|(floating_pane, other_floating_pane)| {
                    floating_pane.get_floating_pane_id()
                        == other_floating_pane.get_floating_pane_id()
                        && floating_pane.is_minimized() == other_floating_pane.is_minimized()
                })
    }
}

/// One floating pane of the session, shown or minimized for the viewing
/// client, named by its id and by the pane that takes the client's input
/// inside it. The
/// frame carries the input pane's title and the floating pane's pane count
/// once each: in the input pane's [`PaneSnapshot`] and the floating pane's
/// [`FloatingPaneSlot`] while the client shows it, and here while the client
/// minimized it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloatingPane {
    /// The viewing client shows the pane. The frame holds the pane's slot in
    /// [`floating_pane_slots`](SessionSnapshot::floating_pane_slots) and its
    /// [`PaneSnapshot`], which holds its title. A client that loses its
    /// floating viewport has every pane it shows minimized by the session in
    /// the same change.
    Shown {
        /// The floating pane's id inside its session.
        floating_pane_id: FloatingPaneId,
        /// The pane that takes the viewing client's input inside the floating
        /// pane.
        pane_id: PaneId,
    },
    /// The viewing client minimized the pane. The frame holds no slot and no
    /// snapshot of it.
    Minimized {
        /// The floating pane's id inside its session.
        floating_pane_id: FloatingPaneId,
        /// The pane that takes the viewing client's input inside the floating
        /// pane.
        pane_id: PaneId,
        /// The pane's name, as [`PaneSnapshot::pane_name`] holds it.
        pane_name: Option<String>,
        /// The pane's folder, as [`PaneSnapshot::pane_folder`] holds it.
        pane_folder: Option<String>,
        /// The panes the floating pane holds.
        pane_count: NonZeroUsize,
        /// Whether a pane of the floating pane waits for a person.
        is_waiting: bool,
    },
}

impl FloatingPane {
    /// The floating pane's id inside its session, shown or minimized.
    #[must_use]
    pub fn get_floating_pane_id(&self) -> FloatingPaneId {
        match self {
            FloatingPane::Shown {
                floating_pane_id, ..
            }
            | FloatingPane::Minimized {
                floating_pane_id, ..
            } => *floating_pane_id,
        }
    }

    /// The pane that takes the viewing client's input inside the floating
    /// pane, shown or minimized.
    #[must_use]
    pub fn get_pane_id(&self) -> PaneId {
        match self {
            FloatingPane::Shown { pane_id, .. } | FloatingPane::Minimized { pane_id, .. } => {
                *pane_id
            }
        }
    }

    /// Whether the viewing client minimized the pane: `true` for
    /// [`FloatingPane::Minimized`].
    #[must_use]
    pub fn is_minimized(&self) -> bool {
        matches!(self, FloatingPane::Minimized { .. })
    }
}

/// One tab's entry in the tab bar: enough to draw the tab list without its full
/// layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabMetadata {
    /// The tab's stable id.
    pub tab_id: TabId,
    /// The tab's display name.
    pub tab_name: String,
    /// The tab's ordinal position in the bar, starting at 0.
    pub tab_index: usize,
    /// Whether this is the client's active tab (drawn with the active marker).
    pub is_active: bool,
    /// Whether a pane of the tab's layout tree waits for a person: the tab
    /// draws `●`. A floating pane belongs to no tab.
    pub has_waiting_pane: bool,
    /// The name of the pane of this tab that the viewing client has focused, or
    /// lands on when it has focused none there, as [`PaneSnapshot::pane_name`]
    /// holds it. `None` for a tab with no such pane.
    pub pane_name: Option<String>,
    /// The folder of that pane, as [`PaneSnapshot::pane_folder`] holds it.
    pub pane_folder: Option<String>,
}

/// The active tab, with its layout already solved into placed pane slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabSnapshot {
    /// The tab's stable id.
    pub tab_id: TabId,
    /// The tab's display name.
    pub tab_name: String,
    /// The tab's solved layout. Its
    /// [`solved_size`](LayoutAreaSnapshot::solved_size) is the viewing
    /// client's own pane area, or `0x0` while that client reports
    /// [`PaneArea::Starving`](koshi_core::geometry::PaneArea::Starving). The
    /// renderer draws the layout at the top-left of the pane area and fills
    /// the cells each pane's grid does not cover with the letterbox color.
    /// While every pane is suppressed, the renderer fills the whole frame
    /// with the "terminal too small" overlay.
    pub layout_area: LayoutAreaSnapshot,
    /// The last committed pane placement that named this tab, or `None` for a
    /// tab that no placement has named.
    pub last_pane_placement: Option<LastPanePlacement>,
}

/// One layout tree solved for the viewing client into placed pane slots: a
/// tab's, or a floating pane's below its titlebar strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutAreaSnapshot {
    /// The size the tree was solved for. The [`pane_slots`](Self::pane_slots)
    /// and [`stack_headers`](Self::stack_headers) rects live in this space
    /// with origin `(0, 0)`.
    pub solved_size: Size,
    /// The solved layout: one [`PaneSlot`] per pane, giving outer and content
    /// rects and coarse status.
    pub pane_slots: Vec<PaneSlot>,
    /// Header strips for stacked panes (title bars for collapsed stack members).
    pub stack_headers: Vec<StackHeader>,
    /// Whether **this snapshot's client** sees the tree tiled, or sees a single
    /// pane zoomed to fill it. Zoom is per client: another client viewing the
    /// same tree in the same frame can carry a different value here.
    pub layout_mode: LayoutMode,
    /// True when the tree has no room to draw and every pane is suppressed.
    pub is_every_pane_suppressed: bool,
    /// Blank cells between two panes that meet along a horizontal or
    /// vertical split, in the [`solved_size`](Self::solved_size) space.
    pub gap_cell_count: u16,
}

impl LayoutAreaSnapshot {
    /// The snapshot of `layout_solve`, a solve at `solved_size` that the
    /// viewing client draws in `layout_mode` with `gap_cell_count` between
    /// split children: its stack headers, its `is_every_pane_suppressed`, and
    /// one [`PaneSlot`] per leaf in solve order, with the outer rect from the
    /// solve, the content rect from [`list_content_rects`], and
    /// `is_suppressed` for each pane in
    /// [`suppressed_pane_ids`](LayoutSolve::suppressed_pane_ids).
    #[must_use]
    pub fn from_layout_solve(
        layout_solve: &LayoutSolve,
        solved_size: Size,
        layout_mode: LayoutMode,
        gap_cell_count: u16,
    ) -> Self {
        let suppressed_pane_ids: HashSet<PaneId> =
            layout_solve.suppressed_pane_ids.iter().copied().collect();
        let pane_slots = layout_solve
            .pane_rects
            .iter()
            .zip(list_content_rects(layout_solve))
            .map(
                |(&(pane_id, outer_rect), (content_pane_id, content_rect))| {
                    debug_assert_eq!(pane_id, content_pane_id);
                    PaneSlot {
                        pane_id,
                        outer_rect,
                        content_rect,
                        is_visible: content_rect.is_some(),
                        is_suppressed: suppressed_pane_ids.contains(&pane_id),
                    }
                },
            )
            .collect();
        Self {
            solved_size,
            pane_slots,
            stack_headers: layout_solve.stack_headers.clone(),
            layout_mode,
            is_every_pane_suppressed: layout_solve.is_every_pane_suppressed,
            gap_cell_count,
        }
    }

    /// Whether the tree holds a slot for `pane_id`, visible or hidden.
    #[must_use]
    pub fn has_pane(&self, pane_id: PaneId) -> bool {
        self.pane_slots
            .iter()
            .any(|pane_slot| pane_slot.pane_id == pane_id)
    }

    /// The slot of `pane_id` when its [`is_visible`](PaneSlot::is_visible) is
    /// `true`. `None` when the tree has no slot for `pane_id`, or the slot is
    /// hidden.
    #[must_use]
    pub fn find_visible_pane_slot(&self, pane_id: PaneId) -> Option<&PaneSlot> {
        self.pane_slots
            .iter()
            .find(|pane_slot| pane_slot.is_visible && pane_slot.pane_id == pane_id)
    }

    /// Whether the viewing client zooms `pane_id` in this tree: its
    /// [`layout_mode`](Self::layout_mode) is `Fullscreen` on `pane_id`.
    #[must_use]
    pub fn is_pane_zoomed(&self, pane_id: PaneId) -> bool {
        self.layout_mode
            == LayoutMode::Fullscreen {
                focused_pane_id: pane_id,
            }
    }
}

/// One pane's placement in the solved layout: where its box sits, its content
/// area, and coarse status flags. Paired with a [`PaneSnapshot`] by
/// [`pane_id`](Self::pane_id).
///
/// The builder keeps these fields consistent: [`is_visible`](Self::is_visible)
/// is true exactly when [`content_rect`](Self::content_rect) is `Some` (the pane has a
/// content area to draw), and an [`is_suppressed`](Self::is_suppressed) pane is not
/// visible. `content_rect` is `None` for three distinct reasons — no room,
/// hidden, or a collapsed stack member — and [`is_suppressed`](Self::is_suppressed)
/// marks the no-room case. A placement slide can keep a pane box visible while
/// its content rect is absent and a stack header for the same pane is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneSlot {
    /// The pane this slot places.
    pub pane_id: PaneId,
    /// The outer pane box, including the 1-cell border gutter.
    pub outer_rect: Rect,
    /// The content area inside the border — the layout-owned rect the PTY was
    /// sized from, taken verbatim from [`list_content_rects`]. `None` when the
    /// pane shows no content (suppressed, hidden, or a collapsed stack member).
    /// The renderer draws cells and places the cursor here and never re-computes
    /// the inset.
    pub content_rect: Option<Rect>,
    /// Whether the pane is currently shown.
    pub is_visible: bool,
    /// Whether the pane is suppressed for lack of room.
    pub is_suppressed: bool,
}

/// One floating pane the viewing client shows, placed for that client.
///
/// The outer rect counts cells from the client's pane-area origin, with no
/// letterbox offset: an outer rect at column `150` draws at pane-area column
/// `150`, also when the client's tiled layout starts at column `60`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloatingPaneSlot {
    /// The floating pane's id inside its session. It stays the same while the
    /// pane that takes the client's input inside the floating pane changes.
    pub floating_pane_id: FloatingPaneId,
    /// The pane that takes the viewing client's input inside the floating
    /// pane: the first pane of its focus history there. One of the panes of
    /// [`layout_area`](Self::layout_area).
    pub pane_id: PaneId,
    /// The floating pane's whole box: the titlebar strip on its first row,
    /// and the layout area on the rows below it
    /// ([`compute_floating_pane_layout_origin`](crate::floating_chrome::compute_floating_pane_layout_origin)).
    /// Outer `(24, 8)` `72x22` → layout area at `(24, 9)`, `72x21`.
    pub outer_rect: Rect,
    /// Whether the viewing client pinned the floating pane at its cell.
    pub is_pinned: bool,
    /// The floating pane's tree, solved for the viewing client, with rects
    /// counted from the first cell below the strip.
    pub layout_area: LayoutAreaSnapshot,
}

impl FloatingPaneSlot {
    /// This slot drawn at `outer_rect` by a slide: the same floating pane, input
    /// pane and pin state, and the layout area scaled to the rows of `outer_rect` below the
    /// strip. Each rect of a pane slot and of a stack header has each of its
    /// edges moved to `edge * scaled / solved` cells, rounded down, per axis.
    /// A scaled pane box of 3x3 cells or more has the content rect inside its
    /// one-cell border, when the slot had one; any other box has none, and is
    /// not visible. The layout mode, the suppression flags and the gap stay.
    ///
    /// A one-pane slot solved over `40x11`, drawn at a `20x6` outer rect, has
    /// its pane box at `(0, 0)` `20x5` and its content rect at `(1, 1)` `18x3`.
    #[must_use]
    pub fn build_resized_slot(&self, outer_rect: Rect) -> FloatingPaneSlot {
        let solved_size = self.layout_area.solved_size;
        let scaled_size = Size {
            column_count: outer_rect.size.column_count,
            row_count: outer_rect
                .size
                .row_count
                .saturating_sub(FLOATING_TITLEBAR_STRIP_ROW_COUNT),
        };
        let scale_edge = |edge: u16, solved_cell_count: u16, scaled_cell_count: u16| -> u16 {
            if solved_cell_count == 0 {
                return 0;
            }
            let scaled_edge =
                u32::from(edge) * u32::from(scaled_cell_count) / u32::from(solved_cell_count);
            u16::try_from(scaled_edge).unwrap_or(u16::MAX)
        };
        let scale_rect = |solved_rect: Rect| -> Rect {
            let left_column = scale_edge(
                solved_rect.origin.column,
                solved_size.column_count,
                scaled_size.column_count,
            );
            let top_row = scale_edge(
                solved_rect.origin.row,
                solved_size.row_count,
                scaled_size.row_count,
            );
            let right_column = scale_edge(
                solved_rect
                    .origin
                    .column
                    .saturating_add(solved_rect.size.column_count),
                solved_size.column_count,
                scaled_size.column_count,
            );
            let bottom_row = scale_edge(
                solved_rect
                    .origin
                    .row
                    .saturating_add(solved_rect.size.row_count),
                solved_size.row_count,
                scaled_size.row_count,
            );
            Rect::from_origin_and_size(
                Point {
                    column: left_column,
                    row: top_row,
                },
                Size {
                    column_count: right_column - left_column,
                    row_count: bottom_row - top_row,
                },
            )
        };
        let pane_slots = self
            .layout_area
            .pane_slots
            .iter()
            .map(|pane_slot| {
                let outer_rect = scale_rect(pane_slot.outer_rect);
                let has_content_room = outer_rect.size.column_count > PANE_BORDER_SIZE.column_count
                    && outer_rect.size.row_count > PANE_BORDER_SIZE.row_count;
                let content_rect =
                    (pane_slot.content_rect.is_some() && has_content_room).then(|| {
                        Rect::from_origin_and_size(
                            Point {
                                column: outer_rect.origin.column + 1,
                                row: outer_rect.origin.row + 1,
                            },
                            Size {
                                column_count: outer_rect.size.column_count
                                    - PANE_BORDER_SIZE.column_count,
                                row_count: outer_rect.size.row_count - PANE_BORDER_SIZE.row_count,
                            },
                        )
                    });
                PaneSlot {
                    pane_id: pane_slot.pane_id,
                    outer_rect,
                    content_rect,
                    is_visible: content_rect.is_some(),
                    is_suppressed: pane_slot.is_suppressed,
                }
            })
            .collect();
        let stack_headers = self
            .layout_area
            .stack_headers
            .iter()
            .map(|stack_header| StackHeader {
                pane_id: stack_header.pane_id,
                header_rect: scale_rect(stack_header.header_rect),
                member_index: stack_header.member_index,
                member_count: stack_header.member_count,
            })
            .collect();
        FloatingPaneSlot {
            floating_pane_id: self.floating_pane_id,
            pane_id: self.pane_id,
            outer_rect,
            is_pinned: self.is_pinned,
            layout_area: LayoutAreaSnapshot {
                solved_size: scaled_size,
                pane_slots,
                stack_headers,
                layout_mode: self.layout_area.layout_mode,
                is_every_pane_suppressed: self.layout_area.is_every_pane_suppressed,
                gap_cell_count: self.layout_area.gap_cell_count,
            },
        }
    }
}

/// One floating pane slot as a frame draws it: the slot, and the outer rect
/// it is drawn at, which a viewer's floating pane move draft can move
/// ([`FrameLayout::list_drawn_floating_pane_slots`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawnFloatingPaneSlot<'a> {
    /// The slot the frame carries.
    pub floating_pane_slot: &'a FloatingPaneSlot,
    /// The outer rect the frame draws the slot at, counted from the pane-area
    /// origin.
    pub outer_rect: Rect,
}

/// Input sequence numbers the session carries for the viewing client's
/// numbered input in one pane.
///
/// Example: a client sent keys numbered `7` and `8`, the pane took both, and
/// `8` is still unsettled: the frame carries `taken_input_sequence = Some(8)`
/// and `settled_input_sequence = Some(7)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaneInputSequences {
    /// The newest numbered input of this client that the pane took.
    pub taken_input_sequence: Option<NonZeroU64>,
    /// The newest numbered input of this client that the pane took at least 50
    /// milliseconds before the session built the frame.
    pub settled_input_sequence: Option<NonZeroU64>,
    /// The newest numbered input of this client that the pane took when the
    /// shell most recently entered its input prompt (`OSC 133 B`).
    pub prompt_input_sequence: Option<NonZeroU64>,
}

/// One pane's content: what the renderer paints inside the content rect of
/// the matching [`PaneSlot`] or [`FloatingPaneSlot`], plus what a mouse event
/// over this pane is answered from.
///
/// Those last fields are not painted. [`mouse_tracking`](Self::mouse_tracking),
/// [`is_alternate_scroll_enabled`](Self::is_alternate_scroll_enabled),
/// [`is_on_alternate_screen`](Self::is_on_alternate_screen),
/// [`has_selection`](Self::has_selection) and
/// [`view_top_row_index`](Self::view_top_row_index) are copied into a
/// [`MousePane`] as the
/// frame is painted, and that is what the viewer's decision reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneSnapshot {
    /// The pane this content belongs to, matched to a [`PaneSlot`] or a
    /// [`FloatingPaneSlot`] by id.
    pub pane_id: PaneId,
    /// The number this client gives the pane in its written link ids, or `None`
    /// in a snapshot the server builds, which draws the pane's cells with no
    /// link. The client sets `Some` on every snapshot it builds.
    pub hyperlink_pane_number: Option<NonZeroU32>,
    /// The pane's name: its program's OSC 0/1/2 title, else the file name of the
    /// program the pane was started with. `None` when neither is known.
    pub pane_name: Option<String>,
    /// The pane's folder, with the session machine's home as `~`, or
    /// `host:/path` for a folder on another host. `None` when unknown.
    pub pane_folder: Option<String>,
    /// The cursor's position and visibility within the content area.
    pub cursor_snapshot: CursorSnapshot,
    /// The visible terminal cells. `None` for a pane that shows nothing this
    /// frame.
    pub terminal_grid_view: Option<GridView>,
    /// The image placements whose rectangles fit inside this view. A remote
    /// viewer can hold the rectangle before its image record arrives. Their
    /// anchors use the same pane-local rows and columns as `terminal_grid_view`.
    pub image_placement_snapshots: Vec<ImagePlacementSnapshot>,
    /// The hyperlinks the visible rows name, top row first and left to right,
    /// each once. Empty when the pane shows no link, or when no entry fit the
    /// frame's byte budget.
    pub hyperlinks: Vec<PaneHyperlink>,
    /// Whether the whole screen is in reverse video (DECSCNM): the renderer
    /// swaps the default foreground and background for every cell.
    pub is_reverse_video: bool,
    /// Which mouse events the pane's program asked to be told about
    /// (`?9`/`?1000`/`?1002`/`?1003`). An event a pane asked for is the
    /// program's; anything it did not ask for is koshi's.
    pub mouse_tracking: MouseTracking,
    /// Whether alternate-scroll mode (`?1007`) is on: on the alternate screen a
    /// wheel tick becomes cursor arrow keys.
    pub is_alternate_scroll_enabled: bool,
    /// Whether the pane is showing the alternate screen. The alternate screen
    /// keeps no scrollback, so there is no view to scroll there.
    pub is_on_alternate_screen: bool,
    /// The absolute line number of the top row this frame shows for the pane —
    /// the same numbering [`koshi_core::command::GridPosition::row_index`] uses, counting
    /// every line the pane has ever pushed into scrollback.
    ///
    /// A press on the pane's `n`-th visible row names line `view_top_row_index + n`.
    /// Absolute line numbers never move, and that answer keeps naming the same
    /// text after more output arrives.
    pub view_top_row_index: u64,
    /// The viewing client's highlighted text in this pane, already cut down to
    /// the rows this frame shows. `None` when the client has nothing highlighted
    /// here, or when the highlight is entirely outside the visible rows.
    pub selection_spans: Option<SelectionSpans>,
    /// Whether the viewing client has a highlight in this pane at all, including
    /// one scrolled entirely out of the visible rows, where
    /// [`selection_spans`](Self::selection_spans) is `None`.
    pub has_selection: bool,
    /// Whether the pane waits for a person: its border, and its stack header
    /// while it is a collapsed stack member, draw in the theme's attention
    /// color.
    pub is_waiting: bool,
    /// Scrollback state for the scroll-position indicator.
    pub scrollback_metadata: ScrollbackMetadata,
    /// Input sequence numbers for the viewing client's numbered input shown in
    /// this pane, or `None` when the client has no value for the pane.
    pub input_sequences: Option<PaneInputSequences>,
}

impl PaneSnapshot {
    /// A snapshot of `pane_id` that shows nothing: no name, no folder, no grid,
    /// no images, a hidden non-blinking cursor at `(0, 0)` with no shape, mouse
    /// tracking off, the primary screen at view row `0`, no highlight, no wait
    /// for a person, and no retained scrollback lines.
    #[must_use]
    pub fn from_empty_pane(pane_id: PaneId) -> Self {
        Self {
            pane_id,
            hyperlink_pane_number: None,
            pane_name: None,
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
            hyperlinks: Vec::new(),
            is_reverse_video: false,
            mouse_tracking: MouseTracking::Off,
            is_alternate_scroll_enabled: false,
            is_on_alternate_screen: false,
            view_top_row_index: 0,
            selection_spans: None,
            has_selection: false,
            is_waiting: false,
            scrollback_metadata: ScrollbackMetadata {
                retained_line_count: 0,
            },
            input_sequences: None,
        }
    }
}

/// One hyperlink that a pane's visible rows name: the id the pane's cells
/// carry, the number the client writes, and the target.
///
/// Example: a pane showing the eight linked cells of `notes.md` holds one
/// entry with link number 17 and the URI `file://host/home/user/project/notes.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneHyperlink {
    /// The id the pane's cells carry in their style.
    pub hyperlink_id: HyperlinkId,
    /// The entry's link number in the pane.
    pub link_number: u64,
    /// The link target.
    pub uri: Arc<str>,
}

impl From<koshi_terminal::state::HyperlinkSnapshot> for PaneHyperlink {
    /// The same entry, in the form the renderer draws from.
    fn from(hyperlink_snapshot: koshi_terminal::state::HyperlinkSnapshot) -> Self {
        PaneHyperlink {
            hyperlink_id: hyperlink_snapshot.hyperlink_id,
            link_number: hyperlink_snapshot.link_number,
            uri: hyperlink_snapshot.uri,
        }
    }
}

/// Which cells of a pane are highlighted this frame, as a column range per
/// visible row.
///
/// The highlight is resolved to the rendered window's own rows and columns
/// before it gets here, so the renderer paints the rows it is handed. Rows are
/// in ascending order, and a row the highlight does not touch has no entry.
///
/// A highlight running from mid-way along row 4 to mid-way along row 6 of an
/// 80-column pane arrives as `[(4, 12, 79), (5, 0, 79), (6, 0, 33)]`: the first
/// row from the start column to its end, whole rows in between, the last row up
/// to its end column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionSpans {
    /// One entry per highlighted row: the row, then the first and last
    /// highlighted column on it. Both columns are inclusive.
    pub row_spans: Vec<(u16, u16, u16)>,
}

impl SelectionSpans {
    /// The highlighted column range on `row_index`, or `None` if it has none.
    #[must_use]
    pub fn find_row_span(&self, row_index: u16) -> Option<(u16, u16)> {
        self.row_spans
            .iter()
            .find(|(candidate_row_index, _, _)| *candidate_row_index == row_index)
            .map(|&(_, start, end)| (start, end))
    }
}

/// The cursor's on-screen position, relative to the content area's origin, plus
/// how it is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorSnapshot {
    /// The cursor's row within the content area, starting at 0.
    pub row_index: u16,
    /// The cursor's column within the content area, starting at 0.
    pub column_index: u16,
    /// Whether the cursor is visible (the app may hide it).
    pub is_visible: bool,
    /// Whether the cursor blinks.
    pub is_blinking: bool,
    /// The shape the cursor is drawn as (DECSCUSR) — a program in the pane
    /// switches it to show its own mode, as vim does between a normal-mode
    /// block and an insert-mode bar — or `None` while the pane has asked for no
    /// shape at all.
    pub shape: Option<CursorShape>,
}

/// How the outer terminal's cursor should look for one frame.
///
/// Only a pane that asked for a look overrides the cursor the user configured
/// in their own terminal. A plain shell never sends DECSCUSR, so focusing one
/// leaves the user's cursor alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorStyle {
    /// The pane asked for no style — the user's own configured cursor stands.
    UserDefault,
    /// The pane asked for this shape, blinking or steady.
    Shaped {
        /// The requested shape.
        shape: CursorShape,
        /// Whether the requested cursor blinks.
        is_blinking: bool,
    },
}

/// The visible rows of one pane, top to bottom, plus how far the view is
/// scrolled back from the tail.
///
/// Each row is a shared [`RowSnapshot`], so cloning a built [`GridView`]
/// copies no cell. A view scrolled back by `view_row_offset` lists that many
/// history rows above the top of the live screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridView {
    /// The visible rows, top to bottom.
    pub row_snapshots: Vec<Arc<RowSnapshot>>,
    /// The column count of the pane. A row holding fewer cells shows nothing
    /// past its last cell, and a row holding more shows its first
    /// `column_count` cells.
    pub column_count: u16,
    /// Rows scrolled up from the live tail; `0` shows the live bottom of the
    /// buffer.
    pub view_row_offset: usize,
}

impl GridView {
    /// The view of every row of `terminal_grid`, scrolled back by
    /// `view_row_offset`.
    #[must_use]
    pub fn from_grid(terminal_grid: &Grid, view_row_offset: usize) -> Self {
        let (_, column_count) = terminal_grid.get_grid_dimensions();
        GridView {
            row_snapshots: terminal_grid.list_row_snapshots().collect(),
            column_count,
            view_row_offset,
        }
    }

    /// The `(row_count, column_count)` the view shows.
    #[must_use]
    pub fn get_view_dimensions(&self) -> (u16, u16) {
        (
            u16::try_from(self.row_snapshots.len()).unwrap_or(u16::MAX),
            self.column_count,
        )
    }

    /// The cell at `row_index`/`column_index`, or `None` past the view's
    /// rows, past its column count, or past the row's last cell.
    #[must_use]
    pub fn get_cell(&self, row_index: u16, column_index: u16) -> Option<&Cell> {
        if column_index >= self.column_count {
            return None;
        }
        self.row_snapshots
            .get(usize::from(row_index))?
            .list_row_cells()
            .get(usize::from(column_index))
    }
}

/// One validated terminal image placement carried in a read-only frame.
///
/// A local snapshot shares the image record and copies no RGBA pixels.
/// A remote frame first carries the placement without a record, then rebuilds
/// the record after its bounded content events pass the wire checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePlacementSnapshot {
    /// The complete cell size and the clipped top and left cells.
    cell_geometry: koshi_core::geometry::ImageCellGeometry,
    /// The terminal-local placement identity.
    placement_id: ImagePlacementId,
    /// The connection-local identity of the image record.
    image_content_id: u64,
    /// The decoded image and its display metadata, when this viewer has it.
    image_record: Option<Arc<ImageRecord>>,
    /// The zero-based row and column of the upper-left covered cell.
    anchor_cell: (u16, u16),
    /// The number of covered columns.
    column_count: u16,
    /// The number of covered rows.
    row_count: u16,
}

impl ImagePlacementSnapshot {
    /// Build a placement with a complete image record and connection-local
    /// content id equal to `image_content_id`.
    ///
    /// Returns `None` when an identity or dimension is zero, the placement
    /// has an anchor plus a row or column count greater than `u16::MAX + 1`,
    /// the record action is `Transmit`, `record.compute_source_rect()` returns an
    /// error, or the decoded image has zero width or height, exceeds
    /// `MAX_IMAGE_SIDE_PIXEL_COUNT`, `MAX_IMAGE_PIXEL_COUNT`, or `MAX_IMAGE_BYTE_COUNT`, or has an
    /// RGBA length other than `width * height * 4`.
    #[must_use]
    pub fn from_image_record(
        placement_id: ImagePlacementId,
        image_record: Arc<ImageRecord>,
        anchor_cell: (u16, u16),
        column_count: u16,
        row_count: u16,
    ) -> Option<Self> {
        Self::with_content_id(
            placement_id,
            placement_id,
            image_record,
            anchor_cell,
            column_count,
            row_count,
        )
    }

    /// Build a placement with a complete image record and `image_content_id`.
    ///
    /// Returns `None` when an identity or dimension is zero, the placement
    /// has an anchor plus a row or column count greater than `u16::MAX + 1`,
    /// the record action is `Transmit`, `record.compute_source_rect()` returns an
    /// error, or the decoded image has zero width or height, exceeds
    /// `MAX_IMAGE_SIDE_PIXEL_COUNT`, `MAX_IMAGE_PIXEL_COUNT`, or `MAX_IMAGE_BYTE_COUNT`, or has an
    /// RGBA length other than `width * height * 4`.
    #[must_use]
    pub fn with_content_id(
        placement_id: ImagePlacementId,
        image_content_id: u64,
        image_record: Arc<ImageRecord>,
        anchor_cell: (u16, u16),
        column_count: u16,
        row_count: u16,
    ) -> Option<Self> {
        if !is_valid_placement(
            placement_id,
            image_content_id,
            anchor_cell,
            column_count,
            row_count,
        ) || image_record.action == ImageAction::Transmit
            || image_record.compute_source_rect().is_err()
            || !is_valid_image_record(&image_record)
        {
            return None;
        }
        Some(Self {
            placement_id,
            image_content_id,
            image_record: Some(image_record),
            anchor_cell,
            column_count,
            row_count,
            cell_geometry: compute_full_image_geometry(column_count, row_count),
        })
    }

    /// Build a placement whose image record is unavailable to this viewer.
    ///
    /// Returns `None` when an identity or dimension is zero, or the placement
    /// has an anchor plus a row or column count greater than `u16::MAX + 1`.
    #[must_use]
    pub fn build_unavailable(
        placement_id: ImagePlacementId,
        image_content_id: u64,
        anchor_cell: (u16, u16),
        column_count: u16,
        row_count: u16,
    ) -> Option<Self> {
        is_valid_placement(
            placement_id,
            image_content_id,
            anchor_cell,
            column_count,
            row_count,
        )
        .then_some(Self {
            placement_id,
            image_content_id,
            image_record: None,
            anchor_cell,
            column_count,
            row_count,
            cell_geometry: compute_full_image_geometry(column_count, row_count),
        })
    }

    /// Return the terminal-local placement identity.
    #[must_use]
    pub fn get_placement_id(&self) -> ImagePlacementId {
        self.placement_id
    }

    /// Return the connection-local identity of the image record.
    #[must_use]
    pub fn get_image_content_id(&self) -> u64 {
        self.image_content_id
    }

    /// Return the complete image record when this viewer received it.
    #[must_use]
    pub fn get_image_record(&self) -> Option<&ImageRecord> {
        self.image_record.as_deref()
    }

    /// Return the shared complete image record.
    #[must_use]
    pub fn clone_image_record(&self) -> Option<Arc<ImageRecord>> {
        self.image_record.as_ref().map(Arc::clone)
    }

    /// Return the zero-based row and column of the placement anchor.
    #[must_use]
    pub fn get_anchor_cell(&self) -> (u16, u16) {
        self.anchor_cell
    }

    /// Return the placement dimensions as `(row_count, column_count)`.
    #[must_use]
    pub fn get_cell_dimensions(&self) -> (u16, u16) {
        (self.row_count, self.column_count)
    }

    /// Set clipping geometry when the visible rectangle fits the complete image.
    ///
    /// Returns `None` when `geometry` does not contain this placement's full
    /// cell size.
    #[must_use]
    pub fn with_cell_geometry(
        mut self,
        cell_geometry: koshi_core::geometry::ImageCellGeometry,
    ) -> Option<Self> {
        if !cell_geometry.is_visible_size_contained(koshi_core::geometry::Size {
            column_count: self.column_count,
            row_count: self.row_count,
        }) {
            return None;
        }
        self.cell_geometry = cell_geometry;
        Some(self)
    }

    /// Return the complete cell size and the clipped top and left cells.
    #[must_use]
    pub fn get_cell_geometry(&self) -> koshi_core::geometry::ImageCellGeometry {
        self.cell_geometry
    }

    /// Copy a terminal placement into the frame while sharing its image record.
    ///
    /// Panics when the terminal supplies an invalid placement or clipping
    /// geometry.
    #[must_use]
    pub fn from_placement(placement: &ImagePlacement) -> Self {
        let (row_count, column_count) = placement.get_image_cell_dimensions();
        Self::with_content_id(
            placement.get_image_placement_id(),
            placement.get_image_content_id(),
            placement.clone_image_record(),
            placement.get_image_anchor(),
            column_count,
            row_count,
        )
        .expect("terminal image placement is valid")
        .with_cell_geometry(placement.get_image_geometry())
        .expect("terminal image clipping is valid")
    }
}

fn compute_full_image_geometry(
    column_count: u16,
    row_count: u16,
) -> koshi_core::geometry::ImageCellGeometry {
    koshi_core::geometry::ImageCellGeometry {
        full_size: koshi_core::geometry::Size {
            column_count,
            row_count,
        },
        cell_offset: koshi_core::geometry::Point { column: 0, row: 0 },
    }
}

fn is_valid_placement(
    placement_id: ImagePlacementId,
    image_content_id: u64,
    anchor_cell: (u16, u16),
    column_count: u16,
    row_count: u16,
) -> bool {
    placement_id != 0
        && image_content_id != 0
        && column_count != 0
        && row_count != 0
        && u32::from(anchor_cell.0) + u32::from(row_count) <= u32::from(u16::MAX) + 1
        && u32::from(anchor_cell.1) + u32::from(column_count) <= u32::from(u16::MAX) + 1
}

fn is_valid_image_record(image_record: &ImageRecord) -> bool {
    let Ok(pixel_width) = usize::try_from(image_record.image.pixel_width) else {
        return false;
    };
    let Ok(pixel_height) = usize::try_from(image_record.image.pixel_height) else {
        return false;
    };
    let Some(pixel_count) = pixel_width.checked_mul(pixel_height) else {
        return false;
    };
    let Some(expected_byte_count) = pixel_count.checked_mul(4) else {
        return false;
    };
    pixel_width > 0
        && pixel_height > 0
        && pixel_width <= MAX_IMAGE_SIDE_PIXEL_COUNT
        && pixel_height <= MAX_IMAGE_SIDE_PIXEL_COUNT
        && pixel_count <= MAX_IMAGE_PIXEL_COUNT
        && expected_byte_count <= MAX_IMAGE_BYTE_COUNT
        && image_record.image.rgba_bytes.len() == expected_byte_count
}

/// A pane's scrollback state. The renderer draws
/// [`retained_line_count`](Self::retained_line_count) as the total in the
/// scroll-position indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbackMetadata {
    /// How many scrollback lines are currently retained.
    pub retained_line_count: usize,
}

/// The viewing client's own state: what this client sees and how it is moded.
///
/// A projection of the client's live state — the fields are copied out, the
/// live client model is not embedded — so each attached client renders its own
/// viewport independently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSnapshot {
    /// The client's stable identifier.
    pub client_id: ClientId,
    /// The client's index as the session assigned it, held by no other
    /// attached client. The same for every frame of one connection.
    pub color_index: u32,
    /// The client's label, at most
    /// [`MAX_CLIENT_LABEL_CELL_COUNT`](koshi_core::client::MAX_CLIENT_LABEL_CELL_COUNT)
    /// cells. Fixed at attach.
    pub label: String,
    /// The client's terminal size in cells.
    pub viewport_size: Size,
    /// The tab the client is currently viewing.
    pub active_tab_id: TabId,
    /// The pane that takes the client's input: its focused floating pane,
    /// else its focused pane in the active tab. `None` when the client focuses
    /// neither. The renderer highlights the pane whose [`PaneSlot::pane_id`]
    /// or [`FloatingPaneSlot::pane_id`] matches, and places the cursor there.
    pub focused_pane_id: Option<PaneId>,
    /// The pane the client focused in its active tab, also while a focused
    /// floating pane takes its input. `None` when the client focuses no pane
    /// in that tab. Pane placement mode places this pane.
    pub active_tab_focused_pane_id: Option<PaneId>,
    /// The client's input mode, as the session has it: it drives the mode tag,
    /// decides whether a paste from the client's own terminal reaches the pane,
    /// and is what `koshi inspect client` reports.
    pub lock_mode: LockMode,
    /// The last lock command that the client's own connection sent and the
    /// session ran or refused before it built this snapshot. `None` before
    /// the session settles one, and again after the session restarts. A viewer
    /// that sent a lock command keeps its own lock mode until a frame names
    /// that command here.
    pub last_settled_lock_command_id: Option<CommandId>,
    /// The last floating pane move that the client's own connection sent,
    /// from its mouse or a key binding, and the session ran before it built
    /// this snapshot. `None` before the session runs one, and again after the
    /// session restarts. A viewer that sent a move keeps drawing the pane at
    /// the move's cell until a frame names that move here.
    pub last_applied_floating_pane_move_command_id: Option<CommandId>,
    /// The last tiled pane placement that the client's own connection
    /// confirmed and the session ran before it built this snapshot. `None`
    /// before the session runs one, and again after the session restarts. A
    /// viewer that confirmed a placement waits until a frame names it here,
    /// and that frame shows the placement.
    pub last_applied_placement_command_id: Option<CommandId>,
    /// Whether this client grabs the mouse for text selection. Adds the `SELECT`
    /// tag to the mode indicator. It is independent of
    /// [`lock_mode`](Self::lock_mode): both can be on at once. The viewer also
    /// reads it off a painted frame to decide whether a press in a mouse-aware
    /// pane begins a highlight.
    pub is_mouse_selection_enabled: bool,
    /// The pane a keystroke from the client types into as this frame shows
    /// it: [`focused_pane_id`](Self::focused_pane_id) when this frame draws
    /// that pane's content. `None` when the client focuses no pane, and when
    /// that pane is suppressed for want of space or hidden behind a zoomed
    /// pane. The viewer names it when it attaches again.
    pub typed_pane_id: Option<PaneId>,
    /// How many times something other than the client's own connection moved
    /// the client's input to another pane, or to no pane. An attach that names
    /// the frame its screen shows continues the count from that frame, plus
    /// `1` when that frame showed another typed pane. The viewer tags each
    /// key, paste and key-fired command with the count of the newest frame it
    /// wrote to its terminal before it read the first byte of that input.
    pub input_pane_moved_by_others_count: u64,
    /// How many key and paste requests the session dropped for a tag below
    /// `input_pane_moved_by_others_count`. An attach that names the frame its
    /// screen shows continues the count from that frame. The viewer posts one
    /// warning for each one this count rises by.
    pub dropped_input_request_count: u64,
    /// The `request_id` of the last input the session took from the client, or
    /// `0` before the first.
    pub last_taken_request_id: u64,
    /// How many times the session refused the client's input on this
    /// connection.
    pub input_refusal_count: u64,
}

#[cfg(test)]
mod tests;
