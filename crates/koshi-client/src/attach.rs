//! The attached client: join a running session and become a second window onto
//! it.
//!
//! A session runs in one of two homes, and the home is picked before the first
//! connection opens. A session on this machine is joined over its control
//! socket: the router turns the value after `koshi join` into that session's
//! address, starting a router first when none runs, and the session's endpoint
//! file holds the token the Hello presents. The Hello and a `Prepare` carrying
//! the Attach are written back to back, and a `Commit` runs the Attach once
//! the session answers `Prepared`, so joining costs two round trips.
//!
//! A session on another machine is joined over TLS through the server serving
//! it: `koshi join --remote <server> [session]` presents the secret that
//! server saved, only a certificate with the fingerprint saved for that server
//! is accepted, and the server resolves the session against the sessions that
//! secret reaches. The server presents that session's endpoint token and writes
//! the Hello on this client's behalf. From the Attach on, both homes speak the
//! same frames on the same loop.
//!
//! With no value at all, `koshi join` offers the sessions running for this
//! user beside the sessions on every saved server that answered inside one
//! deadline, and the one picked names both the session and its home.
//!
//! Session selection and a local endpoint lookup happen before terminal
//! ownership. The terminal owner then captures the controlling terminal's
//! mode and runs one bounded capability probe in raw mode. It restores cooked
//! mode before the connection opens. After the session answers `Attached`, it
//! enters raw mode and starts mouse capture, bracketed paste, extended keyboard
//! input, resize reports, and the alternate screen. A refusal leaves the shell
//! in cooked mode. Example: a bad remote secret after a successful probe leaves
//! the shell in cooked mode and never enters the alternate screen.
//!
//! A session replacing its own process image is not a way out. The session says
//! so before it goes; this client leaves the terminal in every mode it is in
//! and comes back. On this machine it reads that session's endpoint file until
//! it names a new connection token and joins the new socket; on a server it
//! dials that server again, so the certificate, the secret and the scope are
//! checked again. A session that still holds this client's record hands it
//! back, and its first frame paints the same panes back, so the screen does not
//! flicker. A session that cannot hand the record back mints a fresh client,
//! and the viewer takes that id as its own: a restart that could not bring the
//! carried layout back holds no record, a record whose tab closed is not
//! handed back, and a record an earlier attach already claimed is not handed
//! back again. A session that moves this client to another session comes back
//! the same way. The input typed on either side of the restart goes up again
//! under the rules of `sent_input`. While pane placement mode, the move
//! chooser, or floating pane move mode is on, nothing is held.
//!
//! A viewer of a session on a server sends a `Ping` every third of
//! `remote-link-timeout-ms` while it waits for the session's answer to its
//! `Attach`. Once joined, it sends `AttachAnswerReceived` at once, and its
//! next request goes up at once too: a `Ping` on the first link, the size
//! report on each link it gets back, followed by a `Ping`. A `Ping` then
//! follows every third of `remote-link-timeout-ms` after the last one. While no
//! answer to an earlier one is waited for, that `Ping` is a `MeasureRoundTrip`,
//! and the time until its answer is the round trip that `local-echo "auto"` and
//! `link_check` read. The
//! session writes a `Pong` whenever it has written the viewer nothing for a
//! third of `remote-link-timeout-ms`. A viewer that reads nothing on the link
//! for `remote-link-timeout-ms` counts the link as dropped. A write to the
//! session that puts no byte on the link for `remote-link-timeout-ms` ends the
//! thread that writes the link, with the requests it holds. A paste that takes
//! longer than that keeps the link while each socket write puts bytes on it,
//! and the session's `Pong` frames keep reaching the viewer meanwhile.
//! Example: with the default `30000`, a link whose network stops passing bytes
//! drops 30 seconds after the last bytes read. A
//! link to a session on this machine sends no `Ping` and has no limit.
//!
//! A change of this machine's addresses, or its wake from sleep, checks a link
//! to a session on a server sooner (`link_check`). A link whose own address is
//! gone drops at once. Another link gets a `MeasureRoundTrip`, and drops when
//! no byte arrives for 2 seconds plus the last measured round trip. The
//! forwards, the paste uploads and the pane downloads leave a link that drops
//! this way with the viewer. Typed input that gets no byte back for 5 seconds
//! draws `no answer for 5s` on the tab strip.
//!
//! A dropped link to a session on a server is not a way out either, while
//! `remote-reconnect` is on. The viewer draws
//! `RECONNECTING (attempt 1, retry in 1s)` on its tab strip, counting the
//! seconds down to each dial, and `RECONNECTING (attempt 1, dialing)` while a
//! dial runs. It dials that server again — after 1 second, then 2, 4, 8, 16, 32,
//! and 60 seconds before every dial after that — until it joins or the user
//! quits. A key press, a change of this machine's addresses and a wake from
//! sleep start the next dial at once, at most one each second, and that dial
//! takes the place of one that still runs. A server that presents another
//! certificate is dialed again, and the viewer posts one notification about it.
//! A dial the server answers with a refusal — a secret it does not admit, a
//! session that secret does not reach, or a protocol version this build does not
//! accept — is not dialed again, and the viewer stops there.
//! Each dial first reads the saved server at the address the viewer joined
//! through from the saved-server store, dials with the secret and the
//! certificate fingerprint it holds then, and names it by its saved name then:
//! a server renamed with `koshi remote edit` while the viewer was attached is
//! named by its new name. A store that holds no single saved server at that
//! address, or cannot be read, is a refusal, and the viewer stops there too.
//! Each dial also presents the secret the last attach
//! minted, and the session hands that attach's view back for it: the same
//! active tab, the same focused and zoomed pane of each tab, and the same
//! scroll offset of each pane, under the same client id. A session that no
//! longer holds that view, or that still held the viewer's client as attached
//! when the dial arrived, mints a fresh client, and the viewer takes that id
//! as its own. The input that the session did not take, and the input typed while
//! the viewer had no link, go up again under the rules of `sent_input`. On the
//! new link the
//! viewer reads the terminal's size again and reports it. The screen keeps the
//! last frame it drew, at the size it was drawn for, until the viewer joins
//! again — a terminal resized over that stretch repaints when the first frame
//! of the new link arrives. A viewer that stops dialing restores its terminal,
//! then prints the cause it stopped on, `the session continues without you`, and
//! the command that reattaches, and exits non-zero. With `remote-reconnect` off,
//! and for a session on this machine, a dropped link ends the client.
//!
//! The last request on a link this viewer leaves is `Leaving`. Its
//! `is_returning` is `true` when the viewer dials again or comes back after a
//! restart. It is `false` when this terminal goes away or the session moves
//! this viewer to another session: the viewer then waits up to 1 second for
//! the writer thread to hand it to the socket. If the quit keybinding or this
//! terminal going away ends the viewer before it takes the link that a rejoin
//! attempt opens, that link gets `Leaving` with `is_returning` `true`, then
//! closes. The first link of a terminal that cannot be set up does the same.
//! This terminal goes away when a read of its input fails, as a read
//! of a closed terminal does, and on the console close on Windows. On Linux
//! and macOS, `SIGHUP`, `SIGTERM`, `SIGINT` and `SIGQUIT` end the viewer the
//! same way, and once the terminal is restored the process ends by the
//! default action of the last of them that arrived. On Windows, a Ctrl+C or
//! Ctrl+Break signal ends the viewer the same way, and the process then exits
//! with `STATUS_CONTROL_C_EXIT` (`0xC000013A`). A second such signal before
//! the terminal is restored ends the process at once. A signal this process
//! ignores, as `nohup` makes it ignore `SIGHUP`, stays ignored.
//!
//! While the viewer has no link, each attempt to get one back runs on its own
//! thread, and the loop keeps reading this terminal. The keys resolve against
//! the base keymap, never the pane placement keymap. The quit keybinding
//! (`<C-q>` by default, in normal and locked mode) leaves at once: the viewer
//! restores its terminal, prints the session it left and the command that
//! reattaches, and exits zero.
//!
//! The quit keybinding never waits for the session's answer. With a link, the
//! viewer queues `core:quit` behind every earlier request, waits until the
//! writer thread has handed the queue to the socket or 1 second has passed,
//! and ends as detached. The session detaches the client when it reads the
//! quit, or when it sees the connection close.
//!
//! From there the connection carries traffic both ways. The session composes
//! this terminal's own frame — at this terminal's size and scroll position —
//! and pushes it down the event stream, which this loop paints. This terminal's
//! keys, pastes and resizes travel back up the same connection: a key the
//! viewer's keymap does not bind goes up as a key press, a binding that fires
//! is resolved against the action table here, a viewer-local action runs here,
//! a session command goes up, a paste goes up whole, and a resize goes up as
//! the new viewport and the pane area left by the built-in rows.
//! Every request leaves on its own writer thread, so a session slow to take
//! the bytes backs that thread up and never this terminal's input. The stream
//! also carries escapes a pane sent to this terminal itself rather than to the
//! picture — an OSC 9 notification — which the loop writes straight to stdout,
//! and copies for this machine's clipboard (`clipboard_copy`).
//!
//! The mouse is captured for this terminal, and the frame each paint drew is
//! kept beside the viewer, so a mouse event can be placed against the surfaces
//! that were on the screen when it happened. The viewer decides what each event
//! means at once and writes it at once: nothing mouse-shaped ever waits for the
//! session's answer, so as many rounds are on the wire as the loop decided. One
//! pass of the loop writes one round, so the events that arrived together fold
//! into it and every answer only reconciles what the session did.
//!
//! The keymap, the colors, the pane under the pointer, the tab strip's
//! position, and the sequence being typed belong to this terminal. The session
//! reports the input mode and mouse-select state in events and frames. Each pass
//! compares these values with the state shown on the screen and repaints when
//! one changes.

use std::collections::VecDeque;
use std::io;
use std::io::Write;
use std::mem::take;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
#[cfg(unix)]
use std::sync::{LazyLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ratatui::backend::Backend;
use ratatui::crossterm::terminal::size;
use ratatui::crossterm::tty::IsTty;
use ratatui::layout::Rect as RatatuiRect;

use crate::console_colors;
use crate::console_glyphs;
use crate::floating_pane_tray::FloatingPaneTrayAnchor;
use crate::input::{InputReadStamp, KeyOutcome, RequestedClientActionFit};
use crate::motion::{self, SLIDE_DURATION};
use crate::mouse::MouseAction;
use crate::PlacementInputAction;
use crate::{compute_core_pane_area, Client, LinkStatus};
use koshi_config::layer::PartialKoshiConfig;
use koshi_config::types::{ClientConfig, RemoteServerConfig};
use koshi_core::action::{ActionReference, ClientActionKind};
use koshi_core::attention::HeldPane;
use koshi_core::client::ClientOrigin;
use koshi_core::command::{
    Command, CommandEnvelope, CommandResult, CommandSource, FocusPaneArgs, FocusTarget,
    LockModeArgs, PanePlacementAnchor, SwitchSessionArgs, SwitchTarget, TiledPlacementTarget,
    ToggleLockModeArgs, VisualCommand,
};
use koshi_core::constant::{compute_frame_interval, compute_heartbeat_interval};
use koshi_core::event::RejectReason;
use koshi_core::forward::PaneListeningPort;
use koshi_core::geometry::{Direction, PixelCellSize, Rect as CoreRect, Size};
use koshi_core::ids::{ClientId, CommandId, FloatingPaneId, PaneId, SessionId, TabId};
use koshi_core::key::{KeyEventKind, KeyInput, KeySequence};
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseAnswer, MouseInput, MouseKind};
use koshi_core::notification::{NotificationQueue, NotificationSeverity};
use koshi_core::registry::ActionRegistry;
use koshi_core::resolve::{resolve_action_with_scroll_line_count, DispatchPlan, ResolveError};
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::error::IpcError;
use koshi_ipc::event::{IncomingEvent, SessionEvent, ViewerRequest};
use koshi_ipc::image_chunk::ImageChunkFrame;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::placement::PanePlacementPreviewTarget;
use koshi_ipc::protocol::{
    ClientActionRefusal, ClientRequest, ClipboardReadOutcome, ConnectionToken, FiredAction,
    IncomingResponse, IpcRequest, IpcRequestKind, IpcResult, PaintedInputView, ViewerConsent,
    ViewerOpenOutcome, WireMouseAction, MAX_INPUT_AGE_DURATION,
};
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};
use koshi_ipc::remote_wire::{AccessTerm, RemoteSessionListing};
use koshi_ipc::router::{
    resolve_router_endpoint_path, RouterRequestKind, RouterResult, SessionAddress, SessionSelector,
};
use koshi_ipc::transfer::OsFamily;
use koshi_ipc::transfer::TransferStop;
use koshi_ipc::transport::{Connection, FrameReader, FrameWriter, MAX_FRAME_BYTE_COUNT};
use koshi_ipc::wire::{MaybeKnown, WireName};
use koshi_observability::cleanup::{install_panic_hook, TerminalCleanupGuard};
use koshi_renderer::keybinding_hint_popup::KeybindingHintPopupContent;
use koshi_renderer::notification::has_notification_toast_room;
use koshi_renderer::placement::PlacementPreviewError;
use koshi_renderer::snapshot::{
    CommittedRegions, CursorStyle, FloatingPaneSlot, MouseFrame, PanePlacementMessage,
    PanePlacementPresentation, PaneSnapshot, PlacementPreview, PlacementSource, Reconnecting,
    RenderSnapshot, TabSnapshot, ViewerChrome,
};
use koshi_renderer::{solve_painted_client_chip_groups, PaintedClientChipGroups};
use koshi_runtime::executable_watch::ExecutableWatch;
use koshi_runtime::runtime::event::RuntimeEvent;
use koshi_runtime::runtime::painted_update::{
    PaintedUpdateReceiver, ReceivedPaintedFrame, SessionFrame,
};

use crate::terminal;
use crate::terminal::build_hyperlink_uri_by_written_id;
use crate::terminal::TerminalInput;
use access_end::AccessEndWatch;
use koshi_core::ids::{format_session_target, parse_owned_session_id, parse_prefixed_uuid};
use koshi_ipc::endpoint::RESTART_WINDOW_DURATION;
use koshi_link::config::{
    read_viewer_config_files, resolve_shared_sessions_base_directory_for_layer, LoadedAppConfig,
};
use koshi_link::discovery::{self, SessionRow};
use koshi_link::error::CliError;
use koshi_link::forward_client::carrier::{AttachedForwardCarrier, ForwardedPortReader};
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client;
use koshi_link::progress_line::ProgressLine;
use koshi_link::rejoin_claim::{
    read_rejoin_certificate_fingerprint, RejoinClaim, REJOIN_CERTIFICATE_FINGERPRINT_VARIABLE_NAME,
    REJOIN_CLIENT_ID_VARIABLE_NAME, REJOIN_TOKEN_VARIABLE_NAME,
};
use koshi_link::remote_client::dial_stage::{format_dial_stage_text, DialStage};
use koshi_link::remote_client::{
    self, DialError, RemoteLink, SavedServerAtAddressError, SavedServerHandle,
    REMOTE_RESTART_POLL_INTERVAL_DURATION,
};
use koshi_link::router_client::{self, submit_router_request};
use koshi_link::talk;
use link_check::{LinkCheck, LinkCheckStep, MachineSleepClock, NetworkWatch};
use local_echo::{LocalEcho, PredictedEcho};
use pane_download::{EndedDownloadAttempt, PaneDownload};
use pane_link_click::clicked_text::{read_clicked_text, ShownFrame};
use paste_upload::{PasteUpload, PasteUploadEvent, RemoteSession, UploadDestination};
use send_enter_question::{is_pane_input, LineCheck};
use sent_input::{is_input_recent, LostInput, SessionClock, UntakenInput};

mod access_end;
mod automatic_forward;
mod clipboard_copy;
mod clipboard_read_request;
mod forward_start_request;
mod forward_worker;
mod host_write_check;
mod link_check;
mod local_echo;
/// Rebuilding the snapshot this terminal paints from the frame the session
/// sent.
pub mod paint;
mod pane_download;
mod pane_link_click;
mod paste_upload;
mod remote_action_question;
mod remote_server_list_save;
mod send_enter_question;
mod sent_input;
mod session_folder_follow;
mod session_list_link;
mod session_move;
mod viewer_config_watch;
mod viewer_open_request;
mod viewer_socket_request;

#[cfg(test)]
pub(crate) mod tests;

/// The size an attaching client reports when the terminal size cannot be read,
/// which is what a `koshi join` with redirected output finds.
const FALLBACK_VIEWPORT: Size = Size {
    column_count: 80,
    row_count: 24,
};

/// The `request_id` the first request the loop sends carries. The Hello is 1
/// and the Attach is 2.
const FIRST_POST_ATTACH_REQUEST_ID: u64 = 3;

/// How long the first redial after a remote viewer's link dropped waits before
/// it dials: 1 second.
const FIRST_REDIAL_WAIT_DURATION: Duration = Duration::from_secs(1);

/// The longest one redial of an attached terminal waits before it dials: 60
/// seconds.
const MAX_REDIAL_WAIT_DURATION: Duration = Duration::from_secs(60);

/// The longest one redial waits while no terminal is attached, where no key and
/// no change of the network starts a dial: 8 seconds. A terminal that came back
/// after a restart, `koshi upload --remote` and `koshi download --remote` use
/// it.
pub const MAX_UNATTENDED_REDIAL_WAIT_DURATION: Duration = Duration::from_secs(8);

/// The least time between the starts of two dials that a key press or a change
/// of the network asks for: 1 second.
const MIN_DIAL_START_INTERVAL_DURATION: Duration = Duration::from_secs(1);

/// The most keys, fired bindings and pastes an [`InputHold`] holds: 1024.
const MAX_HELD_INPUT_COUNT: usize = 1024;

/// How long quitting with a link waits for the writer thread to hand every
/// queued request to the socket: 1 second.
const MAX_QUIT_WRITE_WAIT_DURATION: Duration = Duration::from_secs(1);

/// The number the first connection of one attachment carries. Coming back after
/// the session replaces its own process image counts up from here.
const INITIAL_CONNECTION_INDEX: u64 = 0;

/// The attention bell: one BEL (`0x07`).
const ATTENTION_BELL_BYTES: &[u8] = b"\x07";
/// The wait before the first retry of a native image frame that failed to
/// paint: 1 ms. Each further failure doubles it.
const FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION: Duration = Duration::from_millis(1);
/// Maximum wakeup after repeated native output failures.
const MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION: Duration = Duration::from_secs(1);

/// Most queued terminal and session events handled before the loop yields to
/// image output, input timers, and outbound requests.
const MAX_INCOMING_EVENT_COUNT_PER_PASS: usize = 16;

/// Most unread terminal and session events retained before their producer waits.
const INCOMING_QUEUE_CAPACITY: usize = MAX_INCOMING_EVENT_COUNT_PER_PASS;

/// Most image bytes copied into the cache during one attachment-loop pass.
const MAX_INCOMING_IMAGE_BYTE_COUNT_PER_BATCH: usize =
    koshi_ipc::frame::MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT;

/// The most decided-but-unwritten mouse actions this client holds, and the most
/// unanswered border moves it remembers: 256. A pile of actions over the cap
/// drops its oldest scrolls, as [`queue_mouse_actions`] says, and the oldest
/// remembered border moves past the cap are forgotten.
const MAX_PENDING_MOUSE_ACTION_COUNT: usize = 256;

/// One border move already written and not yet answered.
///
/// A [`MouseAction::Resize`] names the whole distance from the drag anchor, and
/// [`Client::note_resize_applied`] moves that anchor only when an answer comes
/// back, so every move decided before that answer names cells an earlier move
/// already asked for. This entry is what takes them off: it lives from the write
/// until the answer carrying the same `request_id`, `pane_id` and `border_side`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SentBorderMove {
    /// The round this move went out in.
    request_id: u64,
    /// The pane whose border the move was asked for.
    pane_id: PaneId,
    /// Which of the pane's borders the move was asked for.
    border_side: Direction,
    /// The signed cells the move asked for: `step * count`, so `1` grows the
    /// pane by one cell and `-3` shrinks it by three.
    requested_cell_delta: i32,
}

/// The viewer state a frame paint uses: its chrome, the input mode and
/// mouse-select state, the sequence the hint bar displays, the placement
/// target and its in-pane presentation, the notification revision, and the
/// rows of the keybinding hint popup.
///
/// [`Screen`] holds the value the frame on the screen was drawn with, and
/// compares it against a fresh read at the end of every loop pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewerPaint {
    /// The pane under the pointer and where the tab strip sits, for the tab the
    /// frame on the screen shows.
    pub(crate) chrome: ViewerChrome,
    /// The input mode that owns the viewer's keyboard
    /// ([`Client::get_active_input_mode`]), whose bindings the hint bar lists.
    pub(crate) lock_mode: LockMode,
    /// Whether the frame's viewer takes the mouse for text selection.
    pub(crate) is_mouse_selection_enabled: bool,
    /// The multi-chord sequence being typed, which the hint bar draws as a
    /// breadcrumb ahead of the chords that continue it. `None` when no sequence
    /// is open, and while the open sequence waits for its hint deadline
    /// ([`Client::is_continuation_hint_hidden`]).
    pub(crate) pending_key_sequence: Option<KeySequence>,
    /// The checked placement target outlined in the active pane area.
    pub(crate) placement_target: Option<TiledPlacementTarget>,
    /// The whole-pane visual explanation of this viewer's placement.
    pub(crate) placement_presentation: Option<PanePlacementPresentation>,
    /// The count of changes to what the notification center, the toast and
    /// the notification button draw
    /// ([`NotificationHistory::get_revision`](crate::notification_history::NotificationHistory::get_revision)).
    pub(crate) notification_revision: u64,
    /// The count of changes to the viewer's config layers, whose colors, hint
    /// bar and keybinding hint popup the frame draws
    /// ([`Client::get_config_revision`]).
    pub(crate) config_revision: u64,
    /// The rows of the open keybinding hint popup, or `None` while it is
    /// closed ([`Client::get_keybinding_hint_popup_content`]).
    pub(crate) keybinding_hint_popup_content: Option<Arc<KeybindingHintPopupContent>>,
}

/// What one paint draws for a placement preview: the preview, and the tab it
/// shows at the paint's time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlacementDisplay {
    /// The available preview the paint draws from.
    placement_preview: Arc<PlacementPreview>,
    /// The tab the paint draws in place of the active tab.
    displayed_tab_snapshot: TabSnapshot,
}

/// The viewer-owned slide of the tiled panes from the tab this viewer drew to
/// the tab the newest state gives ([`Screen::update_layout_animation`]).
#[derive(Debug, PartialEq, Eq)]
struct LayoutAnimation {
    /// The tab drawn when this slide began.
    from_tab_snapshot: TabSnapshot,
    /// The tab this slide reaches.
    to_tab_snapshot: TabSnapshot,
    /// The panes this slide moves over the others
    /// ([`ViewerChrome::raised_pane_ids`]).
    raised_pane_ids: Vec<PaneId>,
    /// The monotonic time at which this slide began.
    started_at: Instant,
}

/// The viewer-owned slide of a floating pane's box from `from_outer_rect` to
/// the box the frame draws the pane in. An undock slides the pane from its
/// tiled box, and a restore from its tray tile or the cell under the tray
/// button.
#[derive(Debug)]
struct FloatingPaneSlideAnimation {
    /// The sliding floating pane.
    floating_pane_id: FloatingPaneId,
    /// The box the slide starts from, counted from the pane-area origin.
    from_outer_rect: CoreRect,
    /// The box the slide reaches: the box the frame draws the pane in, counted
    /// from the pane-area origin.
    to_outer_rect: CoreRect,
    /// The monotonic time at which this slide began.
    started_at: Instant,
}

/// The viewer-owned slide of a floating pane that this viewer minimized, from
/// the box it was last drawn in to its tray tile or the cell under the tray
/// button. The slide draws the last drawn content of the floating pane's
/// panes without their images.
#[derive(Debug)]
struct FloatingPaneMinimizeAnimation {
    /// The content of each pane of the floating pane that the last frame
    /// carried, as last drawn, with no image placement.
    pane_snapshots: Vec<PaneSnapshot>,
    /// The floating pane's slot as last drawn: its input pane, its pin state
    /// and its layout area.
    floating_pane_slot: FloatingPaneSlot,
    /// The box the pane was last drawn in, counted from the pane-area origin.
    from_outer_rect: CoreRect,
    /// The pane's tray tile or the cell under the tray button, counted from
    /// the pane-area origin.
    to_outer_rect: CoreRect,
    /// The monotonic time at which this slide began.
    started_at: Instant,
}

impl FloatingPaneMinimizeAnimation {
    /// The box this slide draws its pane in at `current_time`. A slide from
    /// `(16, 4)` `48x13` to `(72, 0)` `1x1` draws at `(44, 2)` `25x7` at
    /// progress `0.5`.
    fn compute_outer_rect(&self, current_time: Instant) -> CoreRect {
        motion::interpolate_rect(
            self.from_outer_rect,
            self.to_outer_rect,
            motion::compute_motion_progress(self.started_at, SLIDE_DURATION, current_time),
        )
    }
}

/// Return whether a layout slide can run from `from_tab_snapshot` to
/// `to_tab_snapshot`: both show the same tab at the same size and layout mode,
/// and neither has every pane suppressed.
fn can_slide_between_tab_snapshots(
    from_tab_snapshot: &TabSnapshot,
    to_tab_snapshot: &TabSnapshot,
) -> bool {
    from_tab_snapshot.tab_id == to_tab_snapshot.tab_id
        && from_tab_snapshot.layout_area.solved_size == to_tab_snapshot.layout_area.solved_size
        && from_tab_snapshot.layout_area.layout_mode == to_tab_snapshot.layout_area.layout_mode
        && !from_tab_snapshot.layout_area.is_every_pane_suppressed
        && !to_tab_snapshot.layout_area.is_every_pane_suppressed
}

impl ViewerPaint {
    /// Read what `client` contributes to a paint of `render_snapshot` that
    /// shows `displayed_active_tab_id` with `committed_regions`. A tab-strip
    /// peek made on any other tab does not apply. The placement message names
    /// tabs from `render_snapshot`'s tab list, and names the session's
    /// refusal of the selected placement target
    /// ([`Client::find_placement_refusal`]).
    pub(crate) fn from_client(
        client: &Client,
        displayed_active_tab_id: TabId,
        render_snapshot: &RenderSnapshot,
        committed_regions: &CommittedRegions,
    ) -> Self {
        ViewerPaint {
            chrome: client.build_viewer_chrome(displayed_active_tab_id, committed_regions),
            lock_mode: client.get_active_input_mode(),
            is_mouse_selection_enabled: client.is_mouse_selection_enabled(),
            pending_key_sequence: if client.is_continuation_hint_hidden() {
                None
            } else {
                client.get_pending_key_sequence().cloned()
            },
            placement_target: client.get_placement_target().cloned(),
            placement_presentation: build_pane_placement_presentation(client, render_snapshot),
            notification_revision: client.get_notification_history().get_revision(),
            config_revision: client.get_config_revision(),
            keybinding_hint_popup_content: client.get_keybinding_hint_popup_content().cloned(),
        }
    }
}

/// Find the hovered pane and the placement handle hover at the pointer cell
/// against `mouse_frame_snapshot`, the frame the next mouse event is placed
/// against, drawn with `viewer_paint`'s chrome and `committed_regions`
/// ([`Client::update_pointer_hover_for_frame`]). Then build
/// `viewer_paint`'s chrome again with the hover found, for the paint that
/// shows `displayed_active_tab_id`.
///
/// Returns the client chip groups solved from `mouse_frame_snapshot` and the
/// groups solved from `displayed_frame_snapshot`. A displayed frame equal to
/// the mouse frame solves once and returns the same groups twice, cloned. A
/// different displayed frame solves again and leaves the painted chrome with
/// no client chip hover.
fn update_painted_pointer_hover(
    client: &mut Client,
    mouse_frame_snapshot: &RenderSnapshot,
    displayed_frame_snapshot: &RenderSnapshot,
    is_mouse_frame_displayed: bool,
    committed_regions: &CommittedRegions,
    displayed_active_tab_id: TabId,
    viewer_paint: &mut ViewerPaint,
) -> PointerHoverClientChipGroups {
    let frame_layout = mouse_frame_snapshot
        .build_painted_frame_layout(viewer_paint.chrome.clone(), committed_regions);
    let viewport_size = client.get_viewport_size();
    let viewport_area = RatatuiRect {
        x: 0,
        y: 0,
        width: viewport_size.column_count,
        height: viewport_size.row_count,
    };
    let mouse_client_chip_groups = solve_painted_client_chip_groups(
        mouse_frame_snapshot,
        committed_regions,
        &viewer_paint.chrome,
        viewport_area,
        client.get_theme(),
    );
    client.update_pointer_hover_for_frame(frame_layout, &mouse_client_chip_groups);
    let raised_pane_ids = std::mem::take(&mut viewer_paint.chrome.raised_pane_ids);
    viewer_paint.chrome = client.build_viewer_chrome(displayed_active_tab_id, committed_regions);
    viewer_paint.chrome.raised_pane_ids = raised_pane_ids;
    if is_mouse_frame_displayed {
        return PointerHoverClientChipGroups {
            mouse_frame_client_chip_groups: mouse_client_chip_groups.clone(),
            painted_client_chip_groups: mouse_client_chip_groups,
        };
    }
    viewer_paint.chrome.tooltip_hover = None;
    let painted_client_chip_groups = solve_painted_client_chip_groups(
        displayed_frame_snapshot,
        committed_regions,
        &viewer_paint.chrome,
        viewport_area,
        client.get_theme(),
    );
    PointerHoverClientChipGroups {
        mouse_frame_client_chip_groups: mouse_client_chip_groups,
        painted_client_chip_groups,
    }
}

/// The client chip groups one paint solves: the groups a mouse event is
/// hit-tested against, and the groups that paint draws.
struct PointerHoverClientChipGroups {
    /// The groups solved from the frame the next mouse event is placed against.
    mouse_frame_client_chip_groups: PaintedClientChipGroups,
    /// The groups solved from the frame the paint draws.
    painted_client_chip_groups: PaintedClientChipGroups,
}

/// The second line of a placement message while the session refuses the
/// selected target.
const PLACEMENT_REFUSAL_DETAIL_TEXT: &str = "Choose another place · Esc to cancel";

/// Describe the proposed positions inside the affected panes. While the
/// session refuses the selected target ([`Client::find_placement_refusal`]),
/// the destination message names that refusal, as
/// [`build_placement_refusal_message`] words it, and the moving pane's message
/// reads `Moving pane cannot go there`.
fn build_pane_placement_presentation(
    client: &Client,
    render_snapshot: &RenderSnapshot,
) -> Option<PanePlacementPresentation> {
    if !client.is_pane_placement_visible() {
        return None;
    }
    let source_pane_id = client.get_placement_source_pane_id()?;
    let destination_tab_label =
        resolve_tab_label(render_snapshot, client.get_placement_destination_tab_id()?);
    let moving_pane_selection_text = if client.is_placement_preview_loading() {
        format!("Moving pane: loading {destination_tab_label}")
    } else {
        "Moving pane: choose a destination".to_string()
    };
    let source_selection_message = PanePlacementMessage {
        full_text: moving_pane_selection_text,
        compact_text: "Moving pane",
        detail_text: Some("Esc to cancel".to_string()),
    };
    let (Some(placement_snapshot), Some(placement_target)) = (
        client.get_placement_snapshot(),
        client.get_placement_target(),
    ) else {
        return Some(PanePlacementPresentation {
            source_pane_id,
            target_pane_ids: Vec::new(),
            source_message: source_selection_message,
            target_message: None,
        });
    };
    let is_cross_tab = placement_snapshot
        .find_source_tab_snapshot()
        .map(|source_tab_snapshot| source_tab_snapshot.tab_snapshot.tab_id)
        != Some(placement_snapshot.destination_tab_id);
    let confirmation_hint = if client.is_placement_confirmation_pending() {
        "Waiting for session"
    } else if client.is_placement_drag_active() {
        "Release to place · Esc to cancel"
    } else {
        "Enter to place · Esc to cancel"
    };
    let (mut target_pane_ids, moving_pane_text, moving_pane_compact_text, target_message) =
        match placement_target {
            TiledPlacementTarget::Swap { target_pane_id } => (
                vec![*target_pane_id],
                "Moving pane will land here".to_string(),
                "Moving pane",
                PanePlacementMessage {
                    full_text: "Other pane will move here".to_string(),
                    compact_text: "Other pane",
                    detail_text: Some("Into the moving pane's old place".to_string()),
                },
            ),
            TiledPlacementTarget::Split {
                anchor, direction, ..
            } => {
                let (target_pane_ids, affected_pane_subject) = match anchor {
                    PanePlacementAnchor::Pane(target_pane_id) => {
                        (vec![*target_pane_id], "Other pane")
                    }
                    PanePlacementAnchor::Group(target_pane_ids) => {
                        (target_pane_ids.clone(), "Other panes")
                    }
                    PanePlacementAnchor::Tab => {
                        let destination_tab_snapshot =
                            placement_snapshot.find_displayed_tab_snapshot();
                        (
                            destination_tab_snapshot
                                .map(|destination_tab_snapshot| {
                                    destination_tab_snapshot
                                        .tab_snapshot
                                        .layout_area
                                        .pane_slots
                                        .iter()
                                        .map(|pane_slot| pane_slot.pane_id)
                                        .collect()
                                })
                                .unwrap_or_default(),
                            "Other panes",
                        )
                    }
                };
                let direction_label = format_placement_direction_label(*direction);
                (
                    target_pane_ids,
                    format!("Moving pane will insert {direction_label}"),
                    "Moving pane",
                    PanePlacementMessage {
                        full_text: format!(
                            "{affected_pane_subject} will make room {direction_label}"
                        ),
                        compact_text: affected_pane_subject,
                        detail_text: None,
                    },
                )
            }
            TiledPlacementTarget::Stack { target_pane_id } => (
                vec![*target_pane_id],
                "Moving pane will open in this stack".to_string(),
                "Moving pane",
                PanePlacementMessage {
                    full_text: "Other pane will stack behind it".to_string(),
                    compact_text: "Other pane",
                    detail_text: None,
                },
            ),
        };
    target_pane_ids.retain(|target_pane_id| *target_pane_id != source_pane_id);
    if let Some(placement_refusal) = client.find_placement_refusal() {
        return Some(PanePlacementPresentation {
            source_pane_id,
            target_message: (!target_pane_ids.is_empty()).then(|| {
                build_placement_refusal_message(
                    placement_refusal,
                    placement_snapshot.destination_tab_id,
                    render_snapshot,
                )
            }),
            target_pane_ids,
            source_message: PanePlacementMessage {
                full_text: "Moving pane cannot go there".to_string(),
                compact_text: "Moving pane",
                detail_text: Some(PLACEMENT_REFUSAL_DETAIL_TEXT.to_string()),
            },
        });
    }
    let moving_pane_detail_text = if client.is_placement_confirmation_pending() {
        confirmation_hint.to_string()
    } else if is_cross_tab {
        match placement_target {
            TiledPlacementTarget::Swap { .. } => {
                match placement_snapshot.find_source_tab_snapshot() {
                    Some(source_tab_snapshot) => format!(
                        "Other pane takes the old place in {}",
                        resolve_tab_label(render_snapshot, source_tab_snapshot.tab_snapshot.tab_id)
                    ),
                    None => format!("In {destination_tab_label}"),
                }
            }
            TiledPlacementTarget::Split { .. } | TiledPlacementTarget::Stack { .. } => {
                format!("In {destination_tab_label}")
            }
        }
    } else {
        confirmation_hint.to_string()
    };
    Some(PanePlacementPresentation {
        source_pane_id,
        target_message: (!target_pane_ids.is_empty()).then_some(target_message),
        target_pane_ids,
        source_message: PanePlacementMessage {
            full_text: if client.is_placement_confirmation_pending() {
                "Placing this pane…".to_string()
            } else {
                moving_pane_text
            },
            compact_text: if client.is_placement_confirmation_pending() {
                "Placing…"
            } else {
                moving_pane_compact_text
            },
            detail_text: Some(moving_pane_detail_text),
        },
    })
}

/// `tab N`, where `N` is the number the tabline shows for tab `tab_id` of
/// `render_snapshot`, or `this tab` for a tab the list does not hold.
fn resolve_tab_label(render_snapshot: &RenderSnapshot, tab_id: TabId) -> String {
    render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter()
        .find(|tab_metadata| tab_metadata.tab_id == tab_id)
        .map_or_else(
            || "this tab".to_string(),
            |tab_metadata| format!("tab {}", tab_metadata.tab_index + 1),
        )
}

/// The destination message for the session's refusal `placement_refusal` of a
/// placement into `destination_tab_id`, naming tabs as [`resolve_tab_label`]
/// reads them from `render_snapshot`:
///
/// - [`PlacementPreviewError::NoRoom`] of the destination tab `tab 2` reads
///   `No room for this pane in tab 2`, and of the source tab `tab 1` reads
///   `No room for the panes left in tab 1`.
/// - [`PlacementPreviewError::NoDestinationTabSize`] for the destination tab
///   `tab 2` reads `No room to show tab 2`.
/// - Every other refusal reads `This place is not available`.
///
/// Each carries [`PLACEMENT_REFUSAL_DETAIL_TEXT`] as its second line.
fn build_placement_refusal_message(
    placement_refusal: &PlacementPreviewError,
    destination_tab_id: TabId,
    render_snapshot: &RenderSnapshot,
) -> PanePlacementMessage {
    let (full_text, compact_text) = match placement_refusal {
        PlacementPreviewError::NoRoom { tab_id } if *tab_id == destination_tab_id => (
            format!(
                "No room for this pane in {}",
                resolve_tab_label(render_snapshot, *tab_id)
            ),
            "No room",
        ),
        PlacementPreviewError::NoRoom { tab_id } => (
            format!(
                "No room for the panes left in {}",
                resolve_tab_label(render_snapshot, *tab_id)
            ),
            "No room",
        ),
        PlacementPreviewError::NoDestinationTabSize => (
            format!(
                "No room to show {}",
                resolve_tab_label(render_snapshot, destination_tab_id)
            ),
            "No room",
        ),
        PlacementPreviewError::UnpreviewedTarget | PlacementPreviewError::LayoutRefusal(_) => {
            ("This place is not available".to_string(), "Not available")
        }
    };
    PanePlacementMessage {
        full_text,
        compact_text,
        detail_text: Some(PLACEMENT_REFUSAL_DETAIL_TEXT.to_string()),
    }
}

/// Return the text for one placement insertion direction.
fn format_placement_direction_label(direction: Direction) -> &'static str {
    match direction {
        Direction::Up => "above",
        Direction::Down => "below",
        Direction::Left => "to the left",
        Direction::Right => "to the right",
    }
}

/// This terminal's screen: the frame drawn on it, the committed region solve,
/// and what the viewer contributed to that frame.
///
/// Every draw goes through here. `draw` paints a session frame and returns its
/// mouse view. `refresh` commits a pending frame or redraws when viewer paint or
/// the placement display changes, or while the tiled panes or a floating pane
/// slide. Enter or mouse release changes the
/// in-pane message to `Placing this pane…` until the session rejects the
/// placement, or a painted frame names it as the client's last applied
/// placement.
struct Screen<B: Backend> {
    /// The paint driver the renderer paints into.
    paint_driver: terminal::PaintDriver<B>,
    /// The output every frame's bytes pass through on their way to this
    /// terminal. The backend of `paint_driver` writes into the same held
    /// bytes.
    frame_output: terminal::TerminalOutput,
    /// The inputs of the last frame drawn, which the next frame compares its
    /// own against to draw only the rows it changes.
    shown_frame_inputs: Option<terminal::FrameInputs>,
    /// The window title used for the last title-write comparison.
    last_window_title: String,
    /// The cursor style used for the last cursor-style-write comparison.
    last_cursor_style: Option<CursorStyle>,
    /// Whether this viewer requested Shift mouse reports from the outer terminal.
    is_shift_mouse_capture_requested: bool,
    /// The snapshot last drawn. A viewer-only change draws it again without
    /// re-reading the frame. Its grids travel behind `Arc`s, and retaining it
    /// copies no cell data. `None` until the first draw.
    last_snapshot: Option<RenderSnapshot>,
    /// The placement preview and the tab the last successful paint drew for
    /// it, or `None` when that paint drew no preview.
    shown_placement_display: Option<PlacementDisplay>,
    /// The active tab drawn by the last successful paint, with any placement
    /// preview and layout slide applied. `None` until the first draw.
    shown_tab_snapshot: Option<TabSnapshot>,
    /// The slide of the tiled panes, if one is active.
    layout_animation: Option<LayoutAnimation>,
    /// The running slides of floating panes after an undock or a restore, one
    /// per pane, in the order they started.
    floating_pane_slide_animations: Vec<FloatingPaneSlideAnimation>,
    /// The running slides of floating panes this viewer minimized, one per
    /// pane, in the order they started.
    floating_pane_minimize_animations: Vec<FloatingPaneMinimizeAnimation>,
    /// The floating pane slots the floating pane slides drew in the last
    /// successful paint ([`update_floating_pane_animations`](Self::update_floating_pane_animations)).
    /// Empty when that paint drew none.
    shown_animated_floating_pane_slots: Vec<FloatingPaneSlot>,
    /// The region solve and input revision committed with the frame on the
    /// screen. It starts with the compiled-in two-row solve.
    committed_regions: CommittedRegions,
    /// What the viewer contributed to the frame on the screen. `None` until the
    /// first draw.
    shown_viewer_paint: Option<ViewerPaint>,
    /// The newest complete snapshot waiting for native image preparation.
    pending_snapshot: Option<RenderSnapshot>,
    /// The image protocol capability of the outer terminal.
    graphics_support: terminal::GraphicsSupport,
    /// Connection-local native image output state.
    image_output_state: terminal::ImageOutputState,
    /// The delay before retrying a failed native frame commit.
    native_retry_delay: Duration,
    /// The next time a failed native frame commit may run again.
    native_retry_at: Option<Instant>,
    /// The cell dimensions reported by the outer terminal.
    cell_size: Option<PixelCellSize>,
    /// What the next paint draws over the session's frame for keys the session
    /// has not answered, or `None` with no such key to draw.
    predicted_echo: Option<PredictedEcho>,
    /// The `predicted_echo` of the last successful paint.
    shown_predicted_echo: Option<PredictedEcho>,
}

impl<B: Backend> Screen<B> {
    /// A screen that has drawn nothing yet, with its image protocol capability.
    /// `frame_output` takes every byte of each frame other than the ones the
    /// backend of `paint_driver` writes. The image output calls
    /// `notify_image_output_ready` when the next paint has new pixels to show.
    fn with_graphics_support(
        paint_driver: terminal::PaintDriver<B>,
        frame_output: terminal::TerminalOutput,
        viewport_size: Size,
        graphics_support: terminal::GraphicsSupport,
        cell_size: Option<PixelCellSize>,
        notify_image_output_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Screen {
            paint_driver,
            frame_output,
            shown_frame_inputs: None,
            last_window_title: String::new(),
            last_cursor_style: None,
            is_shift_mouse_capture_requested: false,
            last_snapshot: None,
            shown_placement_display: None,
            shown_tab_snapshot: None,
            layout_animation: None,
            floating_pane_slide_animations: Vec::new(),
            floating_pane_minimize_animations: Vec::new(),
            shown_animated_floating_pane_slots: Vec::new(),
            committed_regions: CommittedRegions::build_core(viewport_size, 0),
            shown_viewer_paint: None,
            pending_snapshot: None,
            graphics_support,
            image_output_state: terminal::ImageOutputState::from_output_kind(
                terminal::ImageOutputKind::from_support(graphics_support),
                notify_image_output_ready,
            ),
            native_retry_delay: FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION,
            native_retry_at: None,
            cell_size,
            predicted_echo: None,
            shown_predicted_echo: None,
        }
    }

    /// Draw `snapshot`, built from one frame the session sent, and hand back the
    /// frame a mouse event is placed against. Returns `None` when the terminal
    /// rejects the paint.
    ///
    /// It applies the snapshot to `client` and paints from the result. When the
    /// terminal rejects the paint, `client` returns to its state before the
    /// frame: a rejected locked frame leaves the viewer unlocked.
    ///
    /// The returned [`MouseFrame`] holds the committed region solve, where the
    /// surfaces sit, the viewer chrome painted with them, and the per-pane
    /// scroll and mouse fields. That is what the next mouse event is answered
    /// from.
    fn draw_snapshot(
        &mut self,
        client: &mut Client,
        snapshot: RenderSnapshot,
    ) -> Option<MouseFrame> {
        self.pending_snapshot = Some(snapshot);
        self.commit_pending_snapshot(client, Instant::now())
    }

    /// Whether the frame on the screen draws content of the pane `pane_id`: a
    /// visible pane slot of the tab the last paint drew (`shown_tab_snapshot`),
    /// or of a floating pane slot it drew. The floating pane slots are the
    /// last session frame's, with the slides of the last paint in their place
    /// ([`terminal::list_displayed_floating_pane_slots`]), each drawn as the
    /// chrome of the last paint draws it
    /// ([`ViewerChrome::is_floating_pane_slot_drawn`]). Before the first
    /// paint, no pane is drawn.
    ///
    /// Example: in pane placement mode for the tiled pane 1, the floating pane
    /// that holds pane 2 is not drawn, and pane 2 is not drawn.
    fn is_pane_content_drawn(&self, pane_id: PaneId) -> bool {
        let (Some(last_snapshot), Some(shown_tab_snapshot), Some(shown_viewer_paint)) = (
            self.last_snapshot.as_ref(),
            self.shown_tab_snapshot.as_ref(),
            self.shown_viewer_paint.as_ref(),
        ) else {
            return false;
        };
        let shown_layout_area = &shown_tab_snapshot.layout_area;
        shown_layout_area.find_visible_pane_slot(pane_id).is_some()
            || terminal::list_displayed_floating_pane_slots(
                &last_snapshot.session_snapshot.floating_pane_slots,
                &self.shown_animated_floating_pane_slots,
            )
            .any(|floating_pane_slot| {
                shown_viewer_paint
                    .chrome
                    .is_floating_pane_slot_drawn(shown_layout_area, floating_pane_slot)
                    && floating_pane_slot
                        .layout_area
                        .find_visible_pane_slot(pane_id)
                        .is_some()
            })
    }

    /// Keep the outer terminal's Shift mouse reporting request aligned with
    /// this viewer's placement mode, including changes made by session frames.
    fn update_shift_mouse_capture<W: Write>(
        &mut self,
        client: &Client,
        writer: &mut W,
    ) -> io::Result<()> {
        terminal::update_shift_mouse_capture(
            writer,
            client.is_placement_mode_active(),
            &mut self.is_shift_mouse_capture_requested,
        )
    }

    /// Apply the pending frame to `client` and paint it from the result. A
    /// rejected paint puts `client` back as it was before the frame and keeps
    /// the frame pending. Before a native image retry is due, it paints nothing
    /// and changes nothing. The frame starts the floating pane slides of an
    /// undock, a restore and a minimize only while it shows no placement
    /// preview and reduced motion is off. It starts restore and minimize
    /// slides only when the pending frame and the last frame differ in which
    /// floating panes they list or which of them are minimized
    /// ([`SessionSnapshot::has_same_floating_pane_visibility`]),
    /// all from one tray anchor ([`Client::find_floating_pane_tray_anchor`]).
    /// The tray layout that keeps the open tray in step with the pending frame
    /// ([`Client::update_floating_pane_tray`]) is the one that anchor uses.
    /// Before the paint, the client finds the hovered pane and the placement
    /// handle hover at the pointer cell against the frame a mouse event is
    /// placed against: the displayed preview while a placement preview shows,
    /// else the session's frame ([`Client::update_pointer_hover_for_frame`]).
    /// After a paint, the client records the frame's input fields
    /// ([`Client::record_painted_input_view`]): the input read clock takes its
    /// move count, and its dropped count posts its warnings, which show from
    /// the next paint.
    ///
    /// [`SessionSnapshot::has_same_floating_pane_visibility`]: koshi_renderer::snapshot::SessionSnapshot::has_same_floating_pane_visibility
    fn commit_pending_snapshot(
        &mut self,
        client: &mut Client,
        current_time: Instant,
    ) -> Option<MouseFrame> {
        let is_native_image_output = self.image_output_state.get_output_kind().is_some();
        if is_native_image_output
            && self
                .native_retry_at
                .is_some_and(|retry_time| current_time < retry_time)
        {
            return None;
        }
        let viewer_restore_point = client.build_viewer_restore_point();
        client.apply_render_snapshot(self.pending_snapshot.as_ref()?);
        let viewport_size = self
            .pending_snapshot
            .as_ref()?
            .client_snapshot
            .viewport_size;
        let committed_regions = self.compute_committed_regions(viewport_size);
        let open_floating_pane_tray_layout =
            client.update_floating_pane_tray(self.pending_snapshot.as_ref()?, &committed_regions);
        client.update_notification_center(self.pending_snapshot.as_ref()?, &committed_regions);
        let (placement_display, slide_tab_snapshot) =
            self.update_layout_animation(client, current_time);
        if placement_display.is_none() && !client.get_client_config().should_reduce_motion {
            self.start_undock_animations(current_time);
            let pending_snapshot = self.pending_snapshot.as_ref()?;
            let has_floating_pane_visibility_change =
                self.last_snapshot.as_ref().is_some_and(|last_snapshot| {
                    !pending_snapshot
                        .session_snapshot
                        .has_same_floating_pane_visibility(&last_snapshot.session_snapshot)
                });
            if has_floating_pane_visibility_change {
                let floating_pane_tray_anchor = client.find_floating_pane_tray_anchor(
                    pending_snapshot,
                    &committed_regions,
                    open_floating_pane_tray_layout,
                );
                self.start_restore_animations(floating_pane_tray_anchor.as_ref(), current_time);
                self.start_minimize_animations(floating_pane_tray_anchor.as_ref(), current_time);
            }
        }
        let animated_floating_pane_slots =
            self.update_floating_pane_animations(client, placement_display.is_some(), current_time);
        let snapshot = self.pending_snapshot.as_ref()?;
        let displayed_render_snapshot = build_displayed_render_snapshot(
            snapshot,
            placement_display.as_ref(),
            slide_tab_snapshot,
            &animated_floating_pane_slots,
            &self.floating_pane_minimize_animations,
        );
        let displayed_snapshot = displayed_render_snapshot.as_ref().unwrap_or(snapshot);
        client.update_keybinding_hint_popup_content(snapshot);
        let mut frame_paint = ViewerPaint::from_client(
            client,
            displayed_snapshot.client_snapshot.active_tab_id,
            snapshot,
            &committed_regions,
        );
        frame_paint.chrome.raised_pane_ids = self.list_raised_pane_ids();
        let is_mouse_frame_displayed =
            placement_display.is_some() || displayed_render_snapshot.is_none();
        let pointer_hover_chip_groups = update_painted_pointer_hover(
            client,
            if placement_display.is_some() {
                displayed_snapshot
            } else {
                snapshot
            },
            displayed_snapshot,
            is_mouse_frame_displayed,
            &committed_regions,
            displayed_snapshot.client_snapshot.active_tab_id,
            &mut frame_paint,
        );
        self.frame_output
            .set_hyperlink_uri_by_written_id(build_hyperlink_uri_by_written_id(displayed_snapshot));
        let painted_snapshot = self
            .predicted_echo
            .as_ref()
            .and_then(|predicted_echo| predicted_echo.build_echoed_snapshot(displayed_snapshot))
            .unwrap_or_else(|| displayed_snapshot.clone());
        match terminal::paint_frame_with_writer(
            &mut self.frame_output,
            &mut self.paint_driver,
            client,
            painted_snapshot,
            &committed_regions,
            &frame_paint,
            self.graphics_support.get_image_render_mode(),
            &mut self.image_output_state,
            self.cell_size,
            &mut self.shown_frame_inputs,
            &mut self.last_window_title,
            &mut self.last_cursor_style,
            placement_display.as_ref().and_then(|placement_display| {
                placement_display
                    .placement_preview
                    .find_placement_snapshot()
            }),
            placement_display
                .as_ref()
                .map(|placement_display| &placement_display.displayed_tab_snapshot),
            &pointer_hover_chip_groups.painted_client_chip_groups,
        ) {
            Ok(()) => {
                if is_native_image_output {
                    self.native_retry_delay = FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION;
                    self.native_retry_at = None;
                }
            }
            Err(paint_error) => {
                client.restore_viewer(viewer_restore_point);
                warn_paint_error(paint_error);
                if is_native_image_output {
                    self.native_retry_delay = self
                        .native_retry_delay
                        .saturating_mul(2)
                        .min(MAX_IMAGE_OUTPUT_RETRY_DELAY_DURATION);
                    self.native_retry_at = Some(current_time + self.native_retry_delay);
                }
                return None;
            }
        }
        let snapshot = self
            .pending_snapshot
            .take()
            .expect("the committed snapshot is pending");
        let displayed_snapshot = displayed_render_snapshot.as_ref().unwrap_or(&snapshot);
        self.committed_regions = committed_regions.clone();
        let painted_at = Instant::now();
        client.record_painted_notification_center(
            frame_paint.chrome.notification_center.is_some(),
            painted_at,
        );
        let painted_viewer_chrome = frame_paint.chrome.clone();
        self.shown_viewer_paint = Some(frame_paint);
        self.shown_placement_display = placement_display;
        self.shown_animated_floating_pane_slots = animated_floating_pane_slots;
        self.shown_tab_snapshot = Some(
            displayed_snapshot
                .session_snapshot
                .active_tab_snapshot
                .clone(),
        );
        let mouse_frame_snapshot = if self.shown_placement_display.is_some() {
            displayed_snapshot
        } else {
            &snapshot
        };
        let drawn_notifications = client.build_drawn_notifications(
            mouse_frame_snapshot
                .build_painted_frame_layout(painted_viewer_chrome.clone(), &committed_regions),
            painted_at,
        );
        let mouse_frame = MouseFrame::from_snapshot(
            mouse_frame_snapshot,
            committed_regions,
            painted_viewer_chrome.clone(),
            drawn_notifications,
            pointer_hover_chip_groups.mouse_frame_client_chip_groups,
        );
        self.shown_predicted_echo.clone_from(&self.predicted_echo);
        client.record_painted_input_view(
            PaintedInputView {
                typed_pane_id: snapshot.client_snapshot.typed_pane_id,
                input_pane_moved_by_others_count: snapshot
                    .client_snapshot
                    .input_pane_moved_by_others_count,
                dropped_input_request_count: snapshot.client_snapshot.dropped_input_request_count,
            },
            SystemTime::now(),
        );
        self.last_snapshot = Some(snapshot);
        Some(mouse_frame)
    }

    /// The frame on the terminal with the cells it drew, or `None` when the
    /// terminal does not show the last frame drawn, as before the first and after
    /// a failed paint.
    fn find_shown_frame(&self) -> Option<ShownFrame<'_>> {
        Some(ShownFrame {
            render_snapshot: self.shown_frame_inputs.as_ref()?.get_render_snapshot(),
            shown_buffer: self.paint_driver.get_shown_buffer()?,
        })
    }

    /// The newest complete frame, waiting or drawn, or `None` before the first.
    /// After a link drops, it is the last frame drawn from the link before until
    /// the next link's first frame.
    fn find_newest_snapshot(&self) -> Option<&RenderSnapshot> {
        self.pending_snapshot
            .as_ref()
            .or(self.last_snapshot.as_ref())
    }

    /// Commit a pending frame or redraw the last frame when viewer paint, the
    /// placement display or `predicted_echo` changes, or while the tiled panes
    /// or a floating pane slide. Enter or mouse
    /// release changes the in-pane message to `Placing this pane…` until the
    /// session rejects the placement, or a painted frame names it as the
    /// client's last applied placement.
    ///
    /// `active_tab_id` is `Some` after the first frame has been drawn. A viewer
    /// with no changed local state, and no finished image request since its
    /// last paint, draws nothing. A pass that draws finds the hovered pane and
    /// the placement handle hover at the pointer cell first, as
    /// [`Self::commit_pending_snapshot`] does, and puts back the hover it
    /// replaced when the paint fails. A viewer whose viewport no longer matches the
    /// committed region solve draws nothing until the next session frame.
    ///
    /// Each refresh first closes a center that opened for a question once none
    /// waits ([`Client::close_notification_center_without_questions`]). Each
    /// frame written to the terminal records whether it draws the center
    /// ([`Client::record_painted_notification_center`]).
    ///
    /// Each refresh then advances the toast's clock and the notification
    /// center's slide ([`Client::advance_notification_clocks`]), with
    /// [`Self::is_pane_content_drawn`] saying which panes this viewer draws.
    /// When that advance makes an attention bell due, the refresh writes
    /// [`ATTENTION_BELL_BYTES`] to the terminal and flushes, before it draws. The toast's
    /// clock stops while no frame shows, while the viewport differs from the
    /// one the shown frame was committed for, and while the shown frame has
    /// no room for the toast ([`has_notification_toast_room`]): a viewport
    /// with no cell, every pane suppressed, or a pane area that holds no box
    /// 10 columns wide and tall enough for the toast's border rows, its
    /// header row and the first row of its text.
    fn refresh(&mut self, client: &mut Client, active_tab_id: Option<TabId>) -> Option<MouseFrame> {
        self.refresh_at(client, active_tab_id, Instant::now())
    }

    fn refresh_at(
        &mut self,
        client: &mut Client,
        active_tab_id: Option<TabId>,
        current_time: Instant,
    ) -> Option<MouseFrame> {
        self.image_output_state.poll();
        client.hide_expired_reconnected_tag(current_time);
        client.close_notification_center_without_questions();
        let is_toast_paused = client.get_viewport_size() != self.committed_regions.viewport_size
            || self.last_snapshot.as_ref().is_none_or(|last_snapshot| {
                !has_notification_toast_room(last_snapshot.build_painted_frame_layout(
                    ViewerChrome {
                        notification_toast:
                            client.build_notification_toast(&self.committed_regions),
                        ..ViewerChrome::default()
                    },
                    &self.committed_regions,
                ))
            });
        let is_attention_bell_due =
            client.advance_notification_clocks(current_time, is_toast_paused, &|pane_id| {
                self.is_pane_content_drawn(pane_id)
            });
        if is_attention_bell_due {
            if let Err(io_error) = self
                .frame_output
                .write_all(ATTENTION_BELL_BYTES)
                .and_then(|()| self.frame_output.flush())
            {
                tracing::warn!(%io_error, "could not ring the attention bell");
            }
        }
        if self.pending_snapshot.is_some() {
            return self.commit_pending_snapshot(client, current_time);
        }
        active_tab_id?;
        if client.get_viewport_size() != self.committed_regions.viewport_size {
            return None;
        }
        self.last_snapshot.as_ref()?;
        let (placement_display, slide_tab_snapshot) =
            self.update_layout_animation(client, current_time);
        let animated_floating_pane_slots =
            self.update_floating_pane_animations(client, placement_display.is_some(), current_time);
        let snapshot = self.last_snapshot.as_ref()?;
        client.update_keybinding_hint_popup_content(snapshot);
        let displayed_active_tab_id = placement_display.as_ref().map_or(
            snapshot.client_snapshot.active_tab_id,
            |placement_display| placement_display.displayed_tab_snapshot.tab_id,
        );
        let mut viewer_paint = ViewerPaint::from_client(
            client,
            displayed_active_tab_id,
            snapshot,
            &self.committed_regions,
        );
        viewer_paint.chrome.raised_pane_ids = self.list_raised_pane_ids();
        let is_slide_tab_shown = placement_display.is_some()
            || self.shown_tab_snapshot.as_ref()
                == Some(
                    slide_tab_snapshot
                        .as_ref()
                        .unwrap_or(&snapshot.session_snapshot.active_tab_snapshot),
                );
        if self.shown_viewer_paint.as_ref() == Some(&viewer_paint)
            && self.shown_placement_display == placement_display
            && is_slide_tab_shown
            && self.shown_animated_floating_pane_slots == animated_floating_pane_slots
            && self.shown_predicted_echo == self.predicted_echo
            && !self.image_output_state.has_unselected_results()
        {
            return None;
        }
        let displayed_render_snapshot = build_displayed_render_snapshot(
            snapshot,
            placement_display.as_ref(),
            slide_tab_snapshot,
            &animated_floating_pane_slots,
            &self.floating_pane_minimize_animations,
        );
        let displayed_snapshot = displayed_render_snapshot.as_ref().unwrap_or(snapshot);
        let mouse_frame_snapshot = if placement_display.is_some() {
            displayed_snapshot
        } else {
            snapshot
        };
        let shown_pointer_hover = client.pointer_hover;
        let is_mouse_frame_displayed =
            placement_display.is_some() || displayed_render_snapshot.is_none();
        let pointer_hover_chip_groups = update_painted_pointer_hover(
            client,
            mouse_frame_snapshot,
            displayed_snapshot,
            is_mouse_frame_displayed,
            &self.committed_regions,
            displayed_active_tab_id,
            &mut viewer_paint,
        );
        self.frame_output
            .set_hyperlink_uri_by_written_id(build_hyperlink_uri_by_written_id(displayed_snapshot));
        let painted_snapshot = self
            .predicted_echo
            .as_ref()
            .and_then(|predicted_echo| predicted_echo.build_echoed_snapshot(displayed_snapshot))
            .unwrap_or_else(|| displayed_snapshot.clone());
        if !is_frame_committed(terminal::paint_frame_with_writer(
            &mut self.frame_output,
            &mut self.paint_driver,
            client,
            painted_snapshot,
            &self.committed_regions,
            &viewer_paint,
            self.graphics_support.get_image_render_mode(),
            &mut self.image_output_state,
            self.cell_size,
            &mut self.shown_frame_inputs,
            &mut self.last_window_title,
            &mut self.last_cursor_style,
            placement_display.as_ref().and_then(|placement_display| {
                placement_display
                    .placement_preview
                    .find_placement_snapshot()
            }),
            placement_display
                .as_ref()
                .map(|placement_display| &placement_display.displayed_tab_snapshot),
            &pointer_hover_chip_groups.painted_client_chip_groups,
        )) {
            client.pointer_hover = shown_pointer_hover;
            return None;
        }
        self.shown_predicted_echo.clone_from(&self.predicted_echo);
        let painted_at = Instant::now();
        client.record_painted_notification_center(
            viewer_paint.chrome.notification_center.is_some(),
            painted_at,
        );
        let painted_viewer_chrome = viewer_paint.chrome.clone();
        self.shown_viewer_paint = Some(viewer_paint);
        self.shown_placement_display = placement_display;
        self.shown_animated_floating_pane_slots = animated_floating_pane_slots;
        self.shown_tab_snapshot = Some(
            displayed_snapshot
                .session_snapshot
                .active_tab_snapshot
                .clone(),
        );
        let drawn_notifications = client.build_drawn_notifications(
            mouse_frame_snapshot
                .build_painted_frame_layout(painted_viewer_chrome.clone(), &self.committed_regions),
            painted_at,
        );
        Some(MouseFrame::from_snapshot(
            mouse_frame_snapshot,
            self.committed_regions.clone(),
            painted_viewer_chrome.clone(),
            drawn_notifications,
            pointer_hover_chip_groups.mouse_frame_client_chip_groups,
        ))
    }

    /// Start, retarget or end the slide of the tiled panes, and return what a
    /// paint at `current_time` draws: the placement display, or with no
    /// available preview, the active tab the slide draws. The session's answer
    /// to the selected target is built first
    /// ([`Client::update_placement_target_outcome`]).
    ///
    /// The target tab is, with an available held preview
    /// ([`Client::find_held_placement_preview`]), that preview's displayed tab
    /// with the accepted target of the held answer
    /// ([`Client::get_placement_target_outcome`]) placed; else the active tab
    /// of the pending frame, else of the last drawn frame.
    ///
    /// A target whose tab id or layout area differs from the tab the screen
    /// heads to (the running slide's end, else `shown_tab_snapshot`) ends the
    /// running slide. A new slide starts when this paint or the last one shows
    /// a preview, or when the target names another last placement
    /// (`TabSnapshot::last_pane_placement`) than the tab the screen
    /// heads to. It starts from `shown_tab_snapshot`, else from the preview's
    /// displayed tab, the first that passes `can_slide_between_tab_snapshots`
    /// with the target. A target with the same tab id and layout area keeps the
    /// running slide.
    ///
    /// A new slide raises the panes it moves over the others: with a preview
    /// shown by this paint or the last one, that preview's source panes; with a
    /// new last placement, that placement's source panes
    /// (`LastPanePlacement::source_pane_ids`).
    ///
    /// No slide runs with reduced motion on, and a slide ends once
    /// [`SLIDE_DURATION`] has passed. Example: the confirmed frame
    /// of a swap has the slots that the preview drew, and no pane moves.
    fn update_layout_animation(
        &mut self,
        client: &mut Client,
        current_time: Instant,
    ) -> (Option<PlacementDisplay>, Option<TabSnapshot>) {
        client.update_placement_target_outcome();
        let held_placement_preview =
            client
                .find_held_placement_preview()
                .and_then(|placement_preview| {
                    let displayed_tab_snapshot = placement_preview
                        .find_placement_snapshot()?
                        .find_displayed_tab_snapshot()?;
                    Some((placement_preview, &displayed_tab_snapshot.tab_snapshot))
                });
        let target_tab_snapshot = match held_placement_preview {
            Some((_, preview_tab_snapshot)) => client
                .get_placement_target_outcome()
                .and_then(|placement_target_outcome| {
                    placement_target_outcome.placed_preview.as_ref().ok()
                })
                .map_or(preview_tab_snapshot, |placed_preview| {
                    &placed_preview.placed_tab_snapshot.tab_snapshot
                }),
            None => match self
                .pending_snapshot
                .as_ref()
                .or(self.last_snapshot.as_ref())
            {
                Some(snapshot) => &snapshot.session_snapshot.active_tab_snapshot,
                None => return (None, None),
            },
        };
        let heading_tab_snapshot = self
            .layout_animation
            .as_ref()
            .map(|layout_animation| &layout_animation.to_tab_snapshot)
            .or(self.shown_tab_snapshot.as_ref());
        let is_target_moved = heading_tab_snapshot.is_some_and(|heading_tab_snapshot| {
            heading_tab_snapshot.tab_id != target_tab_snapshot.tab_id
                || heading_tab_snapshot.layout_area != target_tab_snapshot.layout_area
        });
        if client.get_client_config().should_reduce_motion {
            self.layout_animation = None;
        } else if is_target_moved {
            let is_preview_change =
                held_placement_preview.is_some() || self.shown_placement_display.is_some();
            let new_pane_placement =
                target_tab_snapshot
                    .last_pane_placement
                    .as_ref()
                    .filter(|last_pane_placement| {
                        heading_tab_snapshot.is_some_and(|heading_tab_snapshot| {
                            heading_tab_snapshot.last_pane_placement.as_ref()
                                != Some(last_pane_placement)
                        })
                    });
            let previewed_placement_snapshot = held_placement_preview
                .map(|(placement_preview, _)| placement_preview)
                .or_else(|| {
                    self.shown_placement_display
                        .as_ref()
                        .map(|placement_display| &placement_display.placement_preview)
                })
                .and_then(|placement_preview| placement_preview.find_placement_snapshot());
            let mut raised_pane_ids = Vec::new();
            if let Some(placement_snapshot) = previewed_placement_snapshot {
                raised_pane_ids.push(placement_snapshot.source_pane_id);
                // A floating pane that docks whole brings every pane the
                // previewed tab does not hold.
                if placement_snapshot.source == PlacementSource::Floating {
                    if let Some(base_tab_snapshot) =
                        placement_snapshot.find_displayed_tab_snapshot()
                    {
                        let base_pane_slots =
                            &base_tab_snapshot.tab_snapshot.layout_area.pane_slots;
                        raised_pane_ids.extend(
                            target_tab_snapshot
                                .layout_area
                                .pane_slots
                                .iter()
                                .map(|pane_slot| pane_slot.pane_id)
                                .filter(|pane_id| {
                                    base_pane_slots
                                        .iter()
                                        .all(|base_slot| base_slot.pane_id != *pane_id)
                                }),
                        );
                    }
                }
            }
            if let Some(last_pane_placement) = new_pane_placement {
                raised_pane_ids.extend_from_slice(&last_pane_placement.source_pane_ids);
            }
            let preview_tab_snapshot =
                held_placement_preview.map(|(_, preview_tab_snapshot)| preview_tab_snapshot);
            self.layout_animation = [self.shown_tab_snapshot.as_ref(), preview_tab_snapshot]
                .into_iter()
                .flatten()
                .find(|from_tab_snapshot| {
                    can_slide_between_tab_snapshots(from_tab_snapshot, target_tab_snapshot)
                })
                .filter(|from_tab_snapshot| {
                    (is_preview_change || new_pane_placement.is_some())
                        && from_tab_snapshot.layout_area != target_tab_snapshot.layout_area
                })
                .map(|from_tab_snapshot| LayoutAnimation {
                    from_tab_snapshot: from_tab_snapshot.clone(),
                    to_tab_snapshot: target_tab_snapshot.clone(),
                    raised_pane_ids,
                    started_at: current_time,
                });
        } else if let Some(layout_animation) = self.layout_animation.as_mut() {
            layout_animation
                .to_tab_snapshot
                .clone_from(target_tab_snapshot);
        }
        let animated_tab_snapshot = self.layout_animation.as_ref().and_then(|layout_animation| {
            let progress = motion::compute_motion_progress(
                layout_animation.started_at,
                SLIDE_DURATION,
                current_time,
            );
            (progress < 1.0).then(|| {
                terminal::interpolate_tab_snapshot(
                    &layout_animation.from_tab_snapshot,
                    &layout_animation.to_tab_snapshot,
                    progress,
                )
            })
        });
        if animated_tab_snapshot.is_none() {
            self.layout_animation = None;
        }
        match held_placement_preview {
            Some((placement_preview, _)) => {
                let displayed_tab_snapshot =
                    animated_tab_snapshot.unwrap_or_else(|| target_tab_snapshot.clone());
                (
                    Some(PlacementDisplay {
                        placement_preview: Arc::clone(placement_preview),
                        displayed_tab_snapshot,
                    }),
                    None,
                )
            }
            None => (None, animated_tab_snapshot),
        }
    }

    /// The panes the running slide of the tiled panes draws over the others,
    /// or none while no slide runs.
    fn list_raised_pane_ids(&self) -> Vec<PaneId> {
        self.layout_animation
            .as_ref()
            .map_or_else(Vec::new, |layout_animation| {
                layout_animation.raised_pane_ids.clone()
            })
    }

    /// Start one slide at `current_time` for each pane that the pending frame
    /// draws floating and the tab this screen drew last shows tiled with
    /// content. A pane whose slide runs already keeps it. Each slide runs from
    /// the pane's tiled box, counted from the pane-area origin of the last
    /// paint ([`terminal::find_tiled_pane_rect_in_pane_area`]).
    ///
    /// A screen that drew `A | B | C` and a pending frame that draws `B` and
    /// `C` floating start two slides. A pane that leaves the tab and is not
    /// floating in the pending frame starts none.
    fn start_undock_animations(&mut self, current_time: Instant) {
        let (Some(pending_snapshot), Some(shown_tab_snapshot)) = (
            self.pending_snapshot.as_ref(),
            self.shown_tab_snapshot.as_ref(),
        ) else {
            return;
        };
        let pane_area_size = self.committed_regions.solved_regions.pane_rect.size;
        for floating_pane_slot in &pending_snapshot.session_snapshot.floating_pane_slots {
            let floating_pane_id = floating_pane_slot.floating_pane_id;
            if self.is_floating_pane_sliding(floating_pane_id) {
                continue;
            }
            if let Some(from_outer_rect) = terminal::find_tiled_pane_rect_in_pane_area(
                shown_tab_snapshot,
                pane_area_size,
                floating_pane_slot.pane_id,
            ) {
                self.floating_pane_slide_animations
                    .push(FloatingPaneSlideAnimation {
                        floating_pane_id,
                        from_outer_rect,
                        to_outer_rect: floating_pane_slot.outer_rect,
                        started_at: current_time,
                    });
            }
        }
    }

    /// Whether a slide after an undock or a restore runs for the floating pane
    /// `floating_pane_id`.
    fn is_floating_pane_sliding(&self, floating_pane_id: FloatingPaneId) -> bool {
        self.floating_pane_slide_animations
            .iter()
            .any(|floating_pane_slide_animation| {
                floating_pane_slide_animation.floating_pane_id == floating_pane_id
            })
    }

    /// Start one slide at `current_time` for each pane that the pending frame
    /// draws floating and the frame this screen drew last names minimized. A
    /// pane whose minimize slide runs slides from the box that slide draws it
    /// in, and its minimize slide ends. Every other pane slides from its box
    /// in `floating_pane_tray_anchor`
    /// ([`FloatingPaneTrayAnchor::find_anchor_rect`]), and a pane with no
    /// such box starts no slide. A pane whose slide after an undock or a
    /// restore runs keeps it.
    ///
    /// With the tray closed and its glyph `⧉` at `(72, 0)` over a pane area at
    /// `(0, 1)`, a pane restored to `(16, 4)` `48x13` slides from `(72, 0)`
    /// `1x1`.
    fn start_restore_animations(
        &mut self,
        floating_pane_tray_anchor: Option<&FloatingPaneTrayAnchor>,
        current_time: Instant,
    ) {
        let (Some(pending_snapshot), Some(last_snapshot)) =
            (self.pending_snapshot.as_ref(), self.last_snapshot.as_ref())
        else {
            return;
        };
        for floating_pane_slot in &pending_snapshot.session_snapshot.floating_pane_slots {
            let floating_pane_id = floating_pane_slot.floating_pane_id;
            let is_minimized_in_last_snapshot = last_snapshot
                .session_snapshot
                .is_floating_pane_minimized(floating_pane_id);
            if !is_minimized_in_last_snapshot || self.is_floating_pane_sliding(floating_pane_id) {
                continue;
            }
            let minimize_animation_index =
                self.floating_pane_minimize_animations
                    .iter()
                    .position(|minimize_animation| {
                        minimize_animation.floating_pane_slot.floating_pane_id == floating_pane_id
                    });
            let from_outer_rect = match minimize_animation_index {
                Some(minimize_animation_index) => self
                    .floating_pane_minimize_animations
                    .remove(minimize_animation_index)
                    .compute_outer_rect(current_time),
                None => match floating_pane_tray_anchor.and_then(|floating_pane_tray_anchor| {
                    floating_pane_tray_anchor
                        .find_anchor_rect(&pending_snapshot.session_snapshot, floating_pane_id)
                }) {
                    Some(tray_anchor_rect) => tray_anchor_rect,
                    None => continue,
                },
            };
            self.floating_pane_slide_animations
                .push(FloatingPaneSlideAnimation {
                    floating_pane_id,
                    from_outer_rect,
                    to_outer_rect: floating_pane_slot.outer_rect,
                    started_at: current_time,
                });
        }
    }

    /// Start one minimize slide at `current_time` for each floating pane that
    /// the frame this screen drew last drew, and the pending frame names
    /// minimized. The slide runs from the box the last paint drew the floating
    /// pane in to its box in `floating_pane_tray_anchor`
    /// ([`FloatingPaneTrayAnchor::find_anchor_rect`]), and draws the last
    /// frame's slot and the last frame's content of its panes with no image
    /// placement. The floating pane's slide after an undock or a restore ends.
    /// A floating pane with no such box, or with no content of any of its
    /// panes in the last frame, starts no slide, and one whose minimize slide
    /// runs keeps it.
    ///
    /// With the tray closed and its glyph `⧉` at `(72, 0)` over a pane area at
    /// `(0, 1)`, a pane drawn at `(16, 4)` `48x13` slides to `(72, 0)` `1x1`.
    fn start_minimize_animations(
        &mut self,
        floating_pane_tray_anchor: Option<&FloatingPaneTrayAnchor>,
        current_time: Instant,
    ) {
        let (Some(pending_snapshot), Some(last_snapshot), Some(shown_viewer_paint)) = (
            self.pending_snapshot.as_ref(),
            self.last_snapshot.as_ref(),
            self.shown_viewer_paint.as_ref(),
        ) else {
            return;
        };
        let last_frame_layout = last_snapshot
            .build_painted_frame_layout(shown_viewer_paint.chrome.clone(), &self.committed_regions);
        for drawn_floating_pane_slot in last_frame_layout.list_drawn_floating_pane_slots() {
            let floating_pane_id = drawn_floating_pane_slot.floating_pane_slot.floating_pane_id;
            let is_minimized = pending_snapshot
                .session_snapshot
                .is_floating_pane_minimized(floating_pane_id);
            let is_minimize_sliding =
                self.floating_pane_minimize_animations
                    .iter()
                    .any(|minimize_animation| {
                        minimize_animation.floating_pane_slot.floating_pane_id == floating_pane_id
                    });
            if !is_minimized || is_minimize_sliding {
                continue;
            }
            let Some(to_outer_rect) =
                floating_pane_tray_anchor.and_then(|floating_pane_tray_anchor| {
                    floating_pane_tray_anchor
                        .find_anchor_rect(&pending_snapshot.session_snapshot, floating_pane_id)
                })
            else {
                continue;
            };
            let floating_pane_slot = drawn_floating_pane_slot.floating_pane_slot;
            let pane_snapshots: Vec<PaneSnapshot> = floating_pane_slot
                .layout_area
                .pane_slots
                .iter()
                .filter_map(|pane_slot| last_snapshot.find_pane_snapshot(pane_slot.pane_id))
                .map(|pane_snapshot| PaneSnapshot {
                    image_placement_snapshots: Vec::new(),
                    ..pane_snapshot.clone()
                })
                .collect();
            if pane_snapshots.is_empty() {
                continue;
            }
            let from_outer_rect = self
                .shown_animated_floating_pane_slots
                .iter()
                .find(|animated_floating_pane_slot| {
                    animated_floating_pane_slot.floating_pane_id == floating_pane_id
                })
                .map_or(
                    drawn_floating_pane_slot.outer_rect,
                    |animated_floating_pane_slot| animated_floating_pane_slot.outer_rect,
                );
            self.floating_pane_slide_animations
                .retain(|floating_pane_slide_animation| {
                    floating_pane_slide_animation.floating_pane_id != floating_pane_id
                });
            self.floating_pane_minimize_animations
                .push(FloatingPaneMinimizeAnimation {
                    pane_snapshots,
                    floating_pane_slot: floating_pane_slot.clone(),
                    from_outer_rect,
                    to_outer_rect,
                    started_at: current_time,
                });
        }
    }

    /// Advance every floating pane slide and return the floating pane slots
    /// they draw at `current_time`: the slides after an undock or a restore,
    /// then the minimize slides, each in the order they started.
    ///
    /// The frame is the pending frame, else the last drawn frame. Every slide
    /// ends, and the result is empty, when `is_placement_shown` is `true` or
    /// reduced motion is on. A slide ends once `SLIDE_DURATION`
    /// has passed. A slide after an undock or a restore also ends when the
    /// frame draws its pane in no floating slot, and draws its pane between
    /// its start box and the frame's floating box. A minimize slide also ends
    /// when the frame names its pane as no minimized floating pane, and draws
    /// its pane between the box it was drawn in and its tray anchor
    /// ([`FloatingPaneMinimizeAnimation::compute_outer_rect`]). Each slide
    /// draws its floating pane's layout area scaled to the box it draws at
    /// ([`FloatingPaneSlot::build_resized_slot`]).
    ///
    /// A slide whose target box changes, the frame's floating box or the tray
    /// anchor, starts again toward the new box from the box the screen shows.
    ///
    /// A pane drawn at `(0, 0)` `40x22` that floats to `(16, 4)` `48x13` draws
    /// at `(8, 2)` `44x17` at progress `0.5`.
    fn update_floating_pane_animations(
        &mut self,
        client: &mut Client,
        is_placement_shown: bool,
        current_time: Instant,
    ) -> Vec<FloatingPaneSlot> {
        let Some(snapshot) = self
            .pending_snapshot
            .as_ref()
            .or(self.last_snapshot.as_ref())
        else {
            return Vec::new();
        };
        if is_placement_shown || client.get_client_config().should_reduce_motion {
            self.floating_pane_slide_animations.clear();
            self.floating_pane_minimize_animations.clear();
            return Vec::new();
        }
        let session_snapshot = &snapshot.session_snapshot;
        let minimize_tray_anchor = if self.floating_pane_minimize_animations.is_empty() {
            None
        } else {
            let open_floating_pane_tray_layout =
                client.update_floating_pane_tray(snapshot, &self.committed_regions);
            client.find_floating_pane_tray_anchor(
                snapshot,
                &self.committed_regions,
                open_floating_pane_tray_layout,
            )
        };
        let shown_animated_floating_pane_slots = &self.shown_animated_floating_pane_slots;
        let find_shown_outer_rect = |floating_pane_id: FloatingPaneId| {
            shown_animated_floating_pane_slots
                .iter()
                .find(|shown_slot| shown_slot.floating_pane_id == floating_pane_id)
                .map(|shown_slot| shown_slot.outer_rect)
        };
        let mut animated_floating_pane_slots = Vec::new();
        self.floating_pane_slide_animations
            .retain_mut(|floating_pane_slide_animation| {
                let floating_pane_slot =
                    session_snapshot
                        .floating_pane_slots
                        .iter()
                        .find(|floating_pane_slot| {
                            floating_pane_slot.floating_pane_id
                                == floating_pane_slide_animation.floating_pane_id
                        });
                let Some(floating_pane_slot) = floating_pane_slot else {
                    return false;
                };
                if floating_pane_slide_animation.to_outer_rect != floating_pane_slot.outer_rect {
                    let floating_pane_id = floating_pane_slide_animation.floating_pane_id;
                    if let Some(shown_outer_rect) = find_shown_outer_rect(floating_pane_id) {
                        floating_pane_slide_animation.from_outer_rect = shown_outer_rect;
                        floating_pane_slide_animation.started_at = current_time;
                    }
                    floating_pane_slide_animation.to_outer_rect = floating_pane_slot.outer_rect;
                }
                let progress = motion::compute_motion_progress(
                    floating_pane_slide_animation.started_at,
                    SLIDE_DURATION,
                    current_time,
                );
                if progress >= 1.0 {
                    return false;
                }
                animated_floating_pane_slots.push(floating_pane_slot.build_resized_slot(
                    motion::interpolate_rect(
                        floating_pane_slide_animation.from_outer_rect,
                        floating_pane_slot.outer_rect,
                        progress,
                    ),
                ));
                true
            });
        self.floating_pane_minimize_animations
            .retain_mut(|minimize_animation| {
                let floating_pane_id = minimize_animation.floating_pane_slot.floating_pane_id;
                let is_minimized = session_snapshot.is_floating_pane_minimized(floating_pane_id);
                let tray_anchor_rect = minimize_tray_anchor.as_ref().and_then(|tray_anchor| {
                    tray_anchor.find_anchor_rect(session_snapshot, floating_pane_id)
                });
                if let Some(tray_anchor_rect) = tray_anchor_rect {
                    if tray_anchor_rect != minimize_animation.to_outer_rect {
                        if let Some(shown_outer_rect) = find_shown_outer_rect(floating_pane_id) {
                            minimize_animation.from_outer_rect = shown_outer_rect;
                            minimize_animation.started_at = current_time;
                        }
                        minimize_animation.to_outer_rect = tray_anchor_rect;
                    }
                }
                let progress = motion::compute_motion_progress(
                    minimize_animation.started_at,
                    SLIDE_DURATION,
                    current_time,
                );
                if !is_minimized || progress >= 1.0 {
                    return false;
                }
                animated_floating_pane_slots.push(
                    minimize_animation
                        .floating_pane_slot
                        .build_resized_slot(minimize_animation.compute_outer_rect(current_time)),
                );
                true
            });
        animated_floating_pane_slots
    }

    /// Return the wait before the retry of a native image frame that failed
    /// to paint, or `None` when no such frame waits. New image pixels wake
    /// the loop through [`Incoming::ImageOutputReady`], not through this
    /// wakeup.
    fn compute_next_image_wakeup_at(&self, current_time: Instant) -> Option<Duration> {
        let is_native_frame_pending =
            self.pending_snapshot.is_some() && self.image_output_state.get_output_kind().is_some();
        let retry_delay = self
            .native_retry_at
            .map_or(self.native_retry_delay, |retry_time| {
                retry_time.saturating_duration_since(current_time)
            });
        is_native_frame_pending.then_some(retry_delay)
    }

    /// Return the next redraw interval for an active layout slide or floating
    /// pane slide: the shorter of
    /// `frame_interval` and the time the animation has left. `None` when no
    /// animation runs.
    fn compute_next_placement_animation_wakeup_at(
        &self,
        current_time: Instant,
        frame_interval: Duration,
    ) -> Option<Duration> {
        let animation_started_at = self
            .layout_animation
            .as_ref()
            .map(|layout_animation| layout_animation.started_at)
            .into_iter()
            .chain(
                self.floating_pane_slide_animations
                    .iter()
                    .map(|floating_pane_slide_animation| floating_pane_slide_animation.started_at),
            )
            .chain(
                self.floating_pane_minimize_animations
                    .iter()
                    .map(|minimize_animation| minimize_animation.started_at),
            )
            .min()?;
        Some(motion::compute_next_motion_wakeup(
            animation_started_at,
            SLIDE_DURATION,
            current_time,
            frame_interval,
        ))
    }

    /// Update the pixel dimensions used to scale native image output.
    fn set_cell_size(&mut self, cell_size: Option<PixelCellSize>) {
        if self.cell_size == cell_size {
            return;
        }
        self.cell_size = cell_size;
        if self
            .image_output_state
            .get_output_kind()
            .is_some_and(|output_kind| {
                matches!(output_kind, terminal::ImageOutputKind::Iterm)
                    || terminal::ImageOutputKind::is_sixel(output_kind)
            })
        {
            self.image_output_state.reset_connection();
            self.native_retry_delay = FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION;
            self.native_retry_at = None;
            if self.pending_snapshot.is_none() {
                self.pending_snapshot.clone_from(&self.last_snapshot);
            }
        }
    }

    /// Record that the client's image records hold `held_image_byte_count`
    /// bytes of decoded pixels. Cached encoded output past the room they
    /// leave in the image budget is dropped.
    fn set_held_image_byte_count(&mut self, held_image_byte_count: u64) {
        self.image_output_state
            .set_held_image_byte_count(held_image_byte_count);
    }

    /// Drop the cached encoded output that reads an image in
    /// `image_content_ids`, which the session released.
    fn release_image_contents(&mut self, image_content_ids: &[u64]) {
        self.image_output_state
            .release_image_contents(image_content_ids);
    }

    /// Reset native output state after the session image cache or connection changes.
    fn reset_connection(&mut self) {
        self.image_output_state.reset_connection();
        self.native_retry_delay = FIRST_IMAGE_OUTPUT_RETRY_DELAY_DURATION;
        self.native_retry_at = None;
        self.shown_placement_display = None;
        self.layout_animation = None;
        self.floating_pane_slide_animations.clear();
        self.floating_pane_minimize_animations.clear();
    }

    /// Forget the session on the screen. The next paint draws the next
    /// session over the cells that the terminal holds, and clears the images
    /// the terminal shows. The window title, the cursor style and the Shift
    /// mouse request stay what the terminal holds.
    fn forget_session(&mut self) {
        self.reset_connection();
        self.shown_frame_inputs = None;
        self.last_snapshot = None;
        self.shown_tab_snapshot = None;
        self.shown_animated_floating_pane_slots.clear();
        self.committed_regions =
            CommittedRegions::build_core(self.committed_regions.viewport_size, 0);
        self.shown_viewer_paint = None;
        self.pending_snapshot = None;
        self.predicted_echo = None;
        self.shown_predicted_echo = None;
    }

    /// Select the compiled-in region solve for a painted frame's viewport.
    ///
    /// A changed frame viewport is a new region input. The revision increases
    /// only when that input changes, so another frame with the same viewport
    /// keeps the same revision.
    fn compute_committed_regions(&self, viewport_size: Size) -> CommittedRegions {
        let region_input_revision = if viewport_size == self.committed_regions.viewport_size {
            self.committed_regions.region_input_revision
        } else {
            self.committed_regions
                .region_input_revision
                .saturating_add(1)
        };
        CommittedRegions::build_core(viewport_size, region_input_revision)
    }
}

/// Return the frame painted in place of `snapshot`:
///
/// - with `placement_display`, `snapshot` showing that display's tab
///   ([`terminal::build_placement_render_snapshot`]);
/// - else with `slide_tab_snapshot` or a non-empty
///   `animated_floating_pane_slots`, `snapshot` with that slide frame, if any,
///   as its active tab, and with `animated_floating_pane_slots`
///   ([`terminal::build_slide_render_snapshot`]). The content
///   of each pane of each floating pane that `floating_pane_minimize_animations`
///   slides joins its pane snapshots;
/// - else `None`, and `snapshot` is painted as it is.
fn build_displayed_render_snapshot(
    snapshot: &RenderSnapshot,
    placement_display: Option<&PlacementDisplay>,
    slide_tab_snapshot: Option<TabSnapshot>,
    animated_floating_pane_slots: &[FloatingPaneSlot],
    floating_pane_minimize_animations: &[FloatingPaneMinimizeAnimation],
) -> Option<RenderSnapshot> {
    if let Some(placement_display) = placement_display {
        let (source_pane_id, _) = placement_display.placement_preview.get_placement_target();
        return Some(terminal::build_placement_render_snapshot(
            snapshot,
            &placement_display.displayed_tab_snapshot,
            source_pane_id,
        ));
    }
    if slide_tab_snapshot.is_none() && animated_floating_pane_slots.is_empty() {
        return None;
    }
    let mut slide_render_snapshot = terminal::build_slide_render_snapshot(
        snapshot,
        slide_tab_snapshot,
        animated_floating_pane_slots,
    );
    slide_render_snapshot.pane_snapshots.extend(
        floating_pane_minimize_animations
            .iter()
            .flat_map(|minimize_animation| minimize_animation.pane_snapshots.iter().cloned()),
    );
    Some(slide_render_snapshot)
}

fn warn_paint_error<BackendError: std::fmt::Debug>(
    paint_error: terminal::PaintError<BackendError>,
) {
    match paint_error {
        terminal::PaintError::Backend(backend_error) => {
            tracing::warn!(?backend_error, "could not paint the frame")
        }
        terminal::PaintError::Image(image_error) => {
            tracing::warn!(%image_error, "could not paint terminal images")
        }
        terminal::PaintError::Output(output_error) => {
            tracing::warn!(%output_error, "could not write the frame to the terminal")
        }
    }
}

/// Report a paint error and return whether the complete frame was committed.
fn is_frame_committed<BackendError: std::fmt::Debug>(
    paint_result: Result<(), terminal::PaintError<BackendError>>,
) -> bool {
    match paint_result {
        Ok(()) => true,
        Err(paint_error) => {
            warn_paint_error(paint_error);
            false
        }
    }
}

/// How an attached client's event stream ended.
#[derive(Debug)]
enum AttachmentEnding {
    /// The server detached this client. The session keeps running.
    Detached,
    /// The session shut down and said so before closing.
    SessionEnded,
    /// The connection broke: the session server is gone, or a link to a
    /// session on another machine read nothing for `remote-link-timeout-ms`.
    ConnectionDied,
    /// This terminal went away, or this process took a termination signal,
    /// while the session kept running.
    TerminalGone,
    /// The session moved this client, and the target showed its first frame.
    SwitchSession(Box<session_move::MovedSession>),
    /// The session is replacing its own process image. The loop waits for the
    /// session's new socket and attaches again on it. A loop that cannot reach
    /// the session's new image ends here, and the report names the restart and
    /// the attach command.
    Restarting,
    /// The session replaced its own process image with a build that refused
    /// this client's protocol version. The koshi at the path this client was
    /// started from runs `koshi join <session id>` in this terminal next,
    /// asking for the client `rejoin_claim` names.
    RestartedIntoIncompatibleBuild {
        /// The client this viewer was and the resume token its last attach
        /// minted. `None` when that attach minted no token.
        rejoin_claim: Option<RejoinClaim>,
    },
    /// A remote viewer dialled again and got a refusal that names the build of
    /// this koshi ([`is_build_refusal`]). The koshi now at the path this client
    /// was started from runs `koshi join --remote` in this terminal next when
    /// it is another program file, asking for the client `rejoin_claim` names.
    /// The session keeps running.
    RemoteRefusedThisBuild {
        /// What the dial was refused with.
        refusal: Box<CliError>,
        /// The client this viewer was and the resume token its last attach
        /// minted. `None` when that attach minted no token.
        rejoin_claim: Option<RejoinClaim>,
    },
    /// The session replaced its own process image, and its new image answered
    /// this client's join with the refusal carried here. The session keeps
    /// running without this client.
    RefusedAfterRestart(Box<CliError>),
    /// A remote viewer's link broke and its redial gave up, carrying the cause
    /// it gave up on: the refusal a dial got, or the panic of an attempt's
    /// thread. The
    /// session keeps running without this viewer.
    LinkLost(Box<CliError>),
    /// The quit keybinding fired while the viewer had no link: during a redial
    /// or while a restarted session was being joined. The session keeps
    /// running without this viewer.
    LeftWhileReconnecting,
}

/// Two endings are equal when they are the same variant carrying the same
/// fields. A [`AttachmentEnding::SwitchSession`] compares its [`SessionId`]. A [`AttachmentEnding::RestartedIntoIncompatibleBuild`]
/// compares its claim: the client id and the resume token. A
/// [`AttachmentEnding::RemoteRefusedThisBuild`] compares its claim and the text
/// its refusal prints. A [`AttachmentEnding::LinkLost`] and a
/// [`AttachmentEnding::RefusedAfterRestart`] compare the text their cause
/// prints, which is what the viewer shows.
impl PartialEq for AttachmentEnding {
    fn eq(&self, other_ending: &Self) -> bool {
        match (self, other_ending) {
            (AttachmentEnding::Detached, AttachmentEnding::Detached)
            | (AttachmentEnding::SessionEnded, AttachmentEnding::SessionEnded)
            | (AttachmentEnding::ConnectionDied, AttachmentEnding::ConnectionDied)
            | (AttachmentEnding::TerminalGone, AttachmentEnding::TerminalGone)
            | (AttachmentEnding::Restarting, AttachmentEnding::Restarting)
            | (AttachmentEnding::LeftWhileReconnecting, AttachmentEnding::LeftWhileReconnecting) => {
                true
            }
            (
                AttachmentEnding::RestartedIntoIncompatibleBuild {
                    rejoin_claim: first_rejoin_claim,
                },
                AttachmentEnding::RestartedIntoIncompatibleBuild {
                    rejoin_claim: second_rejoin_claim,
                },
            ) => first_rejoin_claim == second_rejoin_claim,
            (
                AttachmentEnding::RemoteRefusedThisBuild {
                    refusal: first_refusal,
                    rejoin_claim: first_rejoin_claim,
                },
                AttachmentEnding::RemoteRefusedThisBuild {
                    refusal: second_refusal,
                    rejoin_claim: second_rejoin_claim,
                },
            ) => {
                first_refusal.to_string() == second_refusal.to_string()
                    && first_rejoin_claim == second_rejoin_claim
            }
            (
                AttachmentEnding::SwitchSession(first_moved_session),
                AttachmentEnding::SwitchSession(second_moved_session),
            ) => first_moved_session.session_id == second_moved_session.session_id,
            (AttachmentEnding::LinkLost(first_cause), AttachmentEnding::LinkLost(second_cause)) => {
                first_cause.to_string() == second_cause.to_string()
            }
            (
                AttachmentEnding::RefusedAfterRestart(first_refusal),
                AttachmentEnding::RefusedAfterRestart(second_refusal),
            ) => first_refusal.to_string() == second_refusal.to_string(),
            _ => false,
        }
    }
}

/// One thing the loop reacts to: a frame read off the session's event stream,
/// an event read from this terminal, or the answer of an attempt to get the
/// link back.
///
/// All three arrive on one channel, so one blocking read serves the session,
/// the keyboard and the attempt at once.
enum Incoming {
    /// A read of the open session list said something about one machine.
    SessionList {
        /// The number of the reads that reported it.
        serial: u64,
        /// The machine, `0` for this one.
        machine_index: usize,
        /// What the read says.
        update: crate::session_list::MachineUpdate,
    },
    /// A frame the session wrote, or the read that failed.
    Frame {
        /// Which connection the reader that sent this was reading. A client
        /// that came back after the session replaced its own process image
        /// reads a subsequent connection: connection 0 is the first, 1 the one after
        /// the first restart, and so on.
        connection_index: u64,
        /// The frame itself, or the read that failed. A painted update that
        /// does not decode or apply is a failed read.
        session_event_result: Result<SessionEvent, IpcError>,
    },
    /// The image output has new pixels for the next paint: the worker ended
    /// a request, or a paint left finished Kitty uploads unwritten. The pass
    /// that takes it ends with [`Screen::refresh_at`], which paints them. The
    /// sender drops this event when the channel is full; the events that fill
    /// the channel each end a pass the same way.
    ImageOutputReady,
    /// One answer of the viewer opener worker, ready for the session.
    ViewerOpenFinished {
        /// Which connection the worker received the open request on, as
        /// [`Incoming::Frame`] numbers it.
        connection_index: u64,
        /// Which open request this answers.
        open_on_viewer_request_id: u64,
        /// What opening the targets ended with.
        outcome: ViewerOpenOutcome,
        /// Why the URL scheme an `Always` answer trusts was not added to
        /// `open-url-schemes`, or `None` when none was to be added or it was
        /// added.
        trust_failure_detail: Option<String>,
    },
    /// An opener worker opened nothing: `programs` can run a program and the
    /// person has not approved them.
    ViewerOpenNeedsProgramConsent {
        /// The request, as the worker had it.
        viewer_open_job: Box<viewer_open_request::ViewerOpenJob>,
        /// The targets that need approval.
        programs: Vec<crate::viewer_opener::ProgramTarget>,
        /// As [`Incoming::ViewerOpenFinished::trust_failure_detail`].
        trust_failure_detail: Option<String>,
    },
    /// What a thread of the session folder reported, boxed
    /// ([`Uplink::handle_session_folder_report`]).
    SessionFolder(Box<session_folder_follow::SessionFolderReport>),
    /// An opener worker is done with a target that a person clicked.
    ClickedOpenFinished {
        /// Why it did not open, for that person, or `None` once it opened.
        failure_text: Option<String>,
        /// As [`Incoming::ViewerOpenFinished::trust_failure_detail`].
        trust_failure_detail: Option<String>,
    },
    /// The probe of a socket or pipe that a pane's forward connects to ended.
    SshAgentProbeEnded,
    /// The last part of a painted update the session wrote, applied by the
    /// connection's reader.
    Painted {
        /// Which connection the reader that sent this was reading, as
        /// [`Incoming::Frame`] numbers it.
        connection_index: u64,
        /// The applied update.
        received_painted_frame: Box<ReceivedPaintedFrame>,
    },
    /// One chunk of an image record the session wrote, in the frame the
    /// connection's reader read it in.
    ImageChunk {
        /// Which connection the reader that sent this was reading, as
        /// [`Incoming::Frame`] numbers it.
        connection_index: u64,
        /// The chunk.
        image_chunk_frame: ImageChunkFrame,
    },
    /// One viewer socket stream frame the session wrote.
    ViewerSocketFrame {
        /// Which connection the reader that sent this was reading, as
        /// [`Incoming::Frame`] numbers it.
        connection_index: u64,
        /// The stream frame.
        viewer_socket_frame: koshi_ipc::viewer_socket_stream::ViewerSocketFrame,
    },
    /// Bytes read from one local viewer agent socket.
    ViewerSocketLocalBytes {
        /// Which connection owns the stream.
        connection_index: u64,
        /// Which viewer socket request owns the stream.
        viewer_socket_request_id: u64,
        /// The bytes the agent wrote.
        bytes: Vec<u8>,
        /// The writer's room for those bytes while they queue.
        byte_permit: ViewerSocketBytePermit,
    },
    /// The end of the local agent socket of one viewer socket stream.
    ViewerSocketLocalEnded {
        /// Which connection owns the stream.
        connection_index: u64,
        /// Which viewer socket request owns the stream.
        viewer_socket_request_id: u64,
    },
    /// The local socket writer thread of one viewer socket stream closed
    /// its connection.
    ViewerSocketLocalWriterFinished {
        /// Which connection owns the stream.
        connection_index: u64,
        /// Which viewer socket request owns the stream.
        viewer_socket_request_id: u64,
    },
    /// The result of writing the value of one `Always` answer into a list of the
    /// server's `remote-server` block.
    RemoteServerListSaveFinished {
        /// The list that the value belongs to.
        list_key: remote_server_list_save::RemoteServerListKey,
        /// Why the value was not saved, or `None` when it was saved.
        save_failure_detail: Option<String>,
    },
    /// The answer to the question whether the server may act on this machine
    /// was not written to `koshi.kdl`.
    RemoteActionSaveFailed {
        /// Why the answer was not written.
        remote_action_save_failure_detail: String,
    },
    /// The result of opening the local agent socket of one viewer socket
    /// request.
    ViewerSocketLocalConnectFinished {
        /// Which connection owns the request.
        connection_index: u64,
        /// Which viewer socket request owns the local socket.
        viewer_socket_request_id: u64,
        /// The opened local socket connection, or why it did not open.
        local_connection_result: Result<Connection, IpcError>,
    },
    /// The events of one read of this terminal and the instant it was read,
    /// or this terminal hanging up as a termination signal or a console close
    /// reports it, boxed.
    Input(Box<TerminalInput>),
    /// What one attempt to get the link back ended with. Only
    /// [`run_without_link`] starts an attempt.
    RejoinAttemptEnded {
        /// What it ended with.
        rejoin_answer: RejoinAnswer,
        /// Whether a newer attempt took its place.
        is_superseded: Arc<AtomicBool>,
    },
    /// An address of this machine changed ([`NetworkWatch`]).
    NetworkChanged,
    /// What a worker of the paste upload reported
    /// ([`Uplink::handle_paste_upload_event`]).
    PasteUpload(PasteUploadEvent),
    /// The end of one pane download attempt, boxed
    /// ([`Uplink::handle_ended_download_attempt`]).
    DownloadAttemptEnded(Box<EndedDownloadAttempt>),
    /// One report of the forward worker, boxed
    /// ([`Uplink::handle_forward_worker_report`]).
    ForwardWorkerReport(Box<forward_worker::ForwardWorkerReport>),
    /// A reading of this viewer's config files that differs from the one
    /// before it, boxed ([`viewer_config_watch`]).
    ConfigFilesRead(Box<viewer_config_watch::ConfigFilesRead>),
    /// The result of one clipboard read worker.
    ClipboardReadFinished {
        /// Which connection owns the request.
        connection_index: u64,
        /// Which clipboard read request owns the read.
        clipboard_read_request_id: u64,
        /// The clipboard text or why the read failed.
        outcome: ClipboardReadOutcome,
    },
    /// A worker ended its write of this machine's clipboard
    /// (`clipboard_copy::ClipboardCopies::settle_host_write`).
    HostClipboardWriteEnded,
    /// A report of a move to another session
    /// ([`session_move::SessionMover::handle_report`]).
    SessionMove(session_move::SessionMoveReport),
}

/// What one attempt to get the link back ended with, as its
/// `koshi-attach-rejoin` thread puts it on the loop's channel.
enum RejoinAnswer {
    /// The attempt joined the session on a new connection, held until the
    /// loop takes it, boxed.
    Joined(Box<JoinedSessionGuard>),
    /// The attempt did not reach the session, for the cause carried here. A
    /// redial dials again.
    Unreachable(CliError),
    /// The attempt ended the attachment with the ending carried here.
    Ended(AttachmentEnding),
}

/// A connection that joined the session, held until the viewer takes it with
/// [`release_joined_session`](Self::release_joined_session).
///
/// Dropped before the viewer takes it, it sends
/// `Leaving { is_returning: true }` on its connection, then closes the
/// connection: the session keeps running without this viewer. Example: a quit
/// read before a rejoin attempt's join ends the loop, and the join still on
/// the loop's channel says `Leaving` when the channel is dropped. A join whose
/// rejoin attempt finds the loop's channel gone, and the first join of a
/// terminal that cannot be set up, say `Leaving` the same way.
struct JoinedSessionGuard<Reader = FrameReader> {
    /// The joined connection. `None` once the viewer took it.
    joined_session: Option<JoinedSession<Reader>>,
    /// The `is_returning` of the `Leaving` that an untaken connection sends.
    is_returning: bool,
}

impl JoinedSession {
    /// Split the frames the session sends off this connection.
    fn split_reader(self) -> (FrameReader, JoinedSession<()>) {
        let JoinedSession {
            reader,
            writer,
            connection_token,
            attach_answer,
            attach_answered_at,
            transfer_ticket,
            attach_viewer_consent,
            local_address,
            server_access,
        } = self;
        (
            reader,
            JoinedSession {
                reader: (),
                writer,
                connection_token,
                attach_answer,
                attach_answered_at,
                transfer_ticket,
                attach_viewer_consent,
                local_address,
                server_access,
            },
        )
    }
}

impl<Reader> JoinedSessionGuard<Reader> {
    /// Hold `joined_session` until the viewer takes it.
    fn from_joined_session(joined_session: JoinedSession<Reader>) -> Self {
        JoinedSessionGuard {
            joined_session: Some(joined_session),
            is_returning: true,
        }
    }

    /// Hand the joined connection to the viewer. Nothing is sent on it.
    fn release_joined_session(mut self) -> JoinedSession<Reader> {
        self.joined_session
            .take()
            .expect("the guard holds its connection until it is released")
    }

    /// The client the session minted for this connection.
    fn get_client_id(&self) -> ClientId {
        self.joined_session
            .as_ref()
            .expect("the guard holds its connection until it is released")
            .attach_answer
            .client_id
    }
}

impl<Reader> Drop for JoinedSessionGuard<Reader> {
    /// Send `Leaving` with [`is_returning`](JoinedSessionGuard::is_returning), under the request id
    /// [`FIRST_POST_ATTACH_REQUEST_ID`], on a connection that the viewer did
    /// not take. A connection that the viewer took sends nothing here. A failed
    /// write is logged.
    fn drop(&mut self) {
        let Some(mut joined_session) = self.joined_session.take() else {
            return;
        };
        let leaving_request = IpcRequest {
            request_id: FIRST_POST_ATTACH_REQUEST_ID,
            request_kind: IpcRequestKind::Leaving {
                is_returning: self.is_returning,
            },
        };
        if let Err(write_error) = joined_session.writer.send(&leaving_request) {
            tracing::warn!(
                %write_error,
                "could not tell the session that this viewer left a join it did not take"
            );
        }
    }
}

/// This client's side of the connection: the writer thread that takes its
/// requests, the action table a fired binding is resolved against, the
/// number the next request carries, and the placement target and the local
/// input mode the link last named.
struct Uplink {
    /// The writer thread every request the loop sends goes to, or `None` once
    /// [`drain_request_queue`](Self::drain_request_queue) closed its queue.
    uplink_writer: Option<UplinkWriter>,
    /// The action table a fired binding is turned into commands with. The
    /// session owns its own table and runs those commands; this one only names
    /// what they are.
    registry: ActionRegistry,
    /// The `request_id` the next request carries. It rises over every link of
    /// the attachment.
    next_request_id: u64,
    /// The typed input sent and not yet taken by the session, oldest first
    /// ([`sent_input`]). It lives across links.
    untaken_inputs: VecDeque<UntakenInput>,
    /// The input typed since the link ended, or `None` once more was typed than
    /// an [`InputHold`] holds, and while the link stands.
    offline_hold: Option<InputHold>,
    /// The time the held input that goes up now was typed, or `None` while the
    /// viewer sends input as it is typed. The inner `None` is a time that this
    /// machine could not read.
    held_input_typed_at: Option<Option<MachineUptime>>,
    /// The typed input that did not reach the session and that no notice named
    /// yet.
    lost_input: LostInput,
    /// The `input_refusal_count` this link last answered with
    /// `AcceptInputAfterRefusal`, or `0`.
    answered_input_refusal_count: u64,
    /// The uptime clock of the session's machine.
    session_clock: SessionClock,
    /// When the session last answered an Attach or a heartbeat, on this
    /// machine's uptime clock.
    session_answered_at: Option<MachineUptime>,
    /// The answer check of the link that stands to a session on another
    /// machine. `None` for a session on this machine, and while no link
    /// stands.
    link_check: Option<LinkCheck>,
    /// The check of the line at the pane's prompt after lost input
    /// ([`send_enter_question`]).
    line_check: LineCheck,
    /// The placement target this link last named as the client's pane
    /// placement preview, in the link's Attach or in its last
    /// `SetPanePlacementPreview`, or `None` when it names none.
    sent_placement_preview_target: Option<PanePlacementPreviewTarget>,
    /// Whether this link last said that the client keeps its keys in a local
    /// input mode, in its Attach or in its last `SetViewerLocalInputMode`.
    is_sent_viewer_local_input_mode_on: bool,
    /// Whether this link last said the session may act on this machine, in
    /// its Attach or in its last `SetViewerConsent`.
    sent_viewer_consent: ViewerConsent,
    /// The terminal focus this link last reported in a `TerminalFocus`, or
    /// `None` when it reported none.
    sent_is_terminal_focused: Option<bool>,
    /// The session's name as the last painted frame named it, or its id
    /// before the first frame.
    session_name: String,
    /// The name or address of the server that runs the session, such as
    /// `desk`, as the dial of the newest link read it, or `None` for a session
    /// on this machine.
    server_label: Option<String>,
    /// The warning before the access to that server ends.
    access_end_watch: AccessEndWatch,
    /// Whether the attachment holds a link to the session.
    is_linked: bool,
    /// How many times the attachment's link to the session came back. Each
    /// transfer attempt reports the serial it started under, and a lost
    /// transfer connection of an older serial starts its next attempt at
    /// once.
    link_serial: u64,
    /// The ticket the server handed the attach that holds the link now, or
    /// `None` when the server handed none. Every transfer connection to a
    /// session on a server presents it.
    transfer_ticket: Option<ConnectionToken>,
    /// The `remote-link-timeout-ms` read when the attachment started. Every
    /// Attach of the attachment and every transfer connection to a session on
    /// a server names it.
    remote_link_timeout_ms: u32,
    /// The paste upload, which holds every input from a paste of files until
    /// that paste goes up. It lives across links.
    paste_upload: PasteUpload,
    /// The pane downloads offered to this viewer. They live across links.
    pane_download: PaneDownload,
    /// The forward worker's job queue, or `None` before the carrier's
    /// first start. Lives across links.
    forward_job_sender: Option<mpsc::Sender<forward_worker::ForwardWorkerJob>>,
    /// Tells which loopback ports the forward worker forwards, or `None`
    /// before the carrier's first start.
    forwarded_port_reader: Option<ForwardedPortReader>,
    /// The transfer ticket the forward worker's starts and closes
    /// present, shared with the worker thread. The loop sets it on every
    /// restored link.
    transfer_ticket_slot: Arc<std::sync::Mutex<Option<ConnectionToken>>>,
    /// The loop's incoming queue, which the forward worker sends its
    /// reports onto.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// Whether the forward worker may hold automatic forwards: a port set
    /// went to it after its last `StopAutomaticForwards` or
    /// `EndForwardsWithoutPermission` job.
    is_automatic_forwarding_on: bool,
    /// The numbers of the inputs sent, and the typed text drawn before the
    /// session's frame arrives.
    local_echo: LocalEcho,
    /// Whether a Ctrl+click asks the session for the file under it: the client
    /// is attached from another machine with a grant for the whole session
    /// machine.
    can_find_pane_links: bool,
    /// The system the session said at the attach that it runs on. It says how a
    /// path in the session's panes reads.
    session_os_family: OsFamily,
    /// The Ctrl+click that waits for the session's answer. While it waits, the
    /// mouse actions of a pass stay in the pile at the pass's end. A new
    /// connection starts with none.
    waiting_link_click: Option<pane_link_click::WaitingLinkClick>,
    /// The session folder of the server, or `None` when this terminal follows
    /// none. It lives across links.
    session_folder_follow: Option<session_folder_follow::SessionFolderFollow>,
    /// The move of this terminal to another session.
    session_mover: session_move::SessionMover,
    /// The reads of the open session list.
    session_list_link: session_list_link::SessionListLink,
    /// The shared directory this attachment looks other users' sessions up
    /// in, or `None` when there is none.
    shared_sessions_base_directory: Option<PathBuf>,
    /// The events the move read before this attachment started, oldest first.
    /// The loop takes them before its channel.
    replayed_events: VecDeque<Incoming>,
    /// The image records of the current connection, and its newest painted
    /// update. A new connection after a restart starts it empty.
    image_cache: paint::ImageCache,
}

/// One item the writer thread writes: a numbered JSON request, or one viewer
/// socket stream frame.
enum UplinkFrame {
    Request(Arc<ClientRequest>),
    ViewerSocketBinary {
        frame_head: [u8; koshi_ipc::viewer_socket_stream::VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT],
        frame_body: Vec<u8>,
        byte_permit: Option<ViewerSocketBytePermit>,
    },
}

/// The most queued viewer socket payload bytes one attachment holds.
const MAX_QUEUED_VIEWER_SOCKET_BYTE_COUNT: usize = 1024 * 1024;

/// Queued viewer socket payload bytes shared by one attachment's streams.
#[derive(Default)]
struct ViewerSocketByteBudget {
    queued_byte_count: std::sync::Mutex<usize>,
    room_released: std::sync::Condvar,
}

/// Room in a [`ViewerSocketByteBudget`] for one queued frame, returned on
/// drop after the writer finishes the frame.
struct ViewerSocketBytePermit {
    byte_budget: Arc<ViewerSocketByteBudget>,
    byte_count: usize,
}

impl Drop for ViewerSocketBytePermit {
    fn drop(&mut self) {
        let mut queued_byte_count = self
            .byte_budget
            .queued_byte_count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *queued_byte_count = queued_byte_count.saturating_sub(self.byte_count);
        drop(queued_byte_count);
        self.byte_budget.room_released.notify_all();
    }
}

/// Cancels one viewer socket stream's reader and wakes it from the shared
/// byte budget wait.
struct ViewerSocketStreamCancellation {
    is_cancelled: AtomicBool,
    byte_budget: Arc<ViewerSocketByteBudget>,
}

impl ViewerSocketStreamCancellation {
    fn new(byte_budget: Arc<ViewerSocketByteBudget>) -> Self {
        ViewerSocketStreamCancellation {
            is_cancelled: AtomicBool::new(false),
            byte_budget,
        }
    }

    fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::SeqCst)
    }

    fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::SeqCst);
        let _queued_byte_count = self
            .byte_budget
            .queued_byte_count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.byte_budget.room_released.notify_all();
    }

    fn acquire_byte_permit(&self, byte_count: usize) -> Option<ViewerSocketBytePermit> {
        let mut queued_byte_count = self
            .byte_budget
            .queued_byte_count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if self.is_cancelled() {
                return None;
            }
            if *queued_byte_count == 0
                || (*queued_byte_count).saturating_add(byte_count)
                    <= MAX_QUEUED_VIEWER_SOCKET_BYTE_COUNT
            {
                *queued_byte_count += byte_count;
                return Some(ViewerSocketBytePermit {
                    byte_budget: Arc::clone(&self.byte_budget),
                    byte_count,
                });
            }
            queued_byte_count = self
                .byte_budget
                .room_released
                .wait(queued_byte_count)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

/// One writer thread [`spawn_uplink_writer`] started: the queue it writes from,
/// and the signal of its end.
struct UplinkWriter {
    /// The queue the thread writes from. Dropping it closes the queue, and the
    /// thread ends once it has written every frame already on it.
    request_sender: mpsc::Sender<UplinkFrame>,
    /// Receives each request directly in tests that read sent requests
    /// without waiting for a writer thread.
    #[cfg(test)]
    direct_request_sender: Option<mpsc::Sender<IpcRequest>>,
    /// Reports [`mpsc::RecvTimeoutError::Disconnected`] once the thread has
    /// ended. Nothing is ever sent on it.
    writer_end_receiver: mpsc::Receiver<()>,
    /// The `request_id` of the newest request that the link took, or `0`
    /// before the first.
    last_written_request_id: Arc<AtomicU64>,
}

#[cfg(test)]
impl UplinkWriter {
    /// A writer whose requests reach `request_sender` directly and owns no
    /// thread.
    fn from_request_sender(request_sender: mpsc::Sender<IpcRequest>) -> Self {
        let (frame_sender, _frame_receiver) = mpsc::channel::<UplinkFrame>();
        UplinkWriter {
            request_sender: frame_sender,
            direct_request_sender: Some(request_sender),
            writer_end_receiver: mpsc::channel().1,
            last_written_request_id: Arc::new(AtomicU64::new(u64::MAX)),
        }
    }
}

impl Uplink {
    /// Queue one request for the writer thread, numbering it, and give back the
    /// `request_id` it carried. The queue takes it whatever the socket is
    /// doing, so this never waits. `local_echo` numbers and predicts the inputs
    /// the request carries first ([`LocalEcho::record_request`]).
    ///
    /// A request that carries typed input
    /// ([`IpcRequestKind::is_typed_input`]) names the time it was typed: the
    /// time of the held input that goes up now, and else the time of this call.
    /// It stays in `untaken_inputs` until the session takes it.
    ///
    /// Typed input and a `MeasureRoundTrip` start the wait for an answer of the
    /// session ([`LinkCheck::note_request_sent`]).
    ///
    /// A request over the frame cap is dropped by the writer and never
    /// answered. A queue nobody takes from is a writer thread that has ended,
    /// which only a broken connection does; the reading half meets that same
    /// connection and reports it. With the queue closed, the request is
    /// dropped and the number is still taken.
    fn send_request(&mut self, mut request_kind: IpcRequestKind) -> u64 {
        let request_id = self.next_request_id;
        let sent_at = Instant::now();
        self.local_echo
            .record_request(&mut request_kind, request_id, sent_at);
        let is_round_trip_request = matches!(request_kind, IpcRequestKind::MeasureRoundTrip);
        if is_round_trip_request {
            self.session_clock
                .note_round_trip_request(request_id, MachineUptime::read());
        }
        let is_typed_input = request_kind.is_typed_input();
        if let Some(link_check) = &mut self.link_check {
            if is_typed_input || is_round_trip_request {
                link_check.note_request_sent(is_round_trip_request.then_some(request_id), sent_at);
            }
        }
        let typed_at = if is_typed_input {
            self.held_input_typed_at.unwrap_or_else(MachineUptime::read)
        } else {
            None
        };
        let client_request = Arc::new(ClientRequest {
            request_id,
            typed_at: self.session_clock.find_session_uptime(typed_at),
            request_kind,
        });
        if is_typed_input {
            self.untaken_inputs.push_back(UntakenInput {
                client_request: Arc::clone(&client_request),
                typed_at,
            });
        }
        self.next_request_id += 1;
        if let Some(uplink_writer) = &self.uplink_writer {
            #[cfg(test)]
            if let Some(direct_request_sender) = &uplink_writer.direct_request_sender {
                let _ = direct_request_sender.send(IpcRequest {
                    request_id,
                    request_kind: client_request.request_kind.clone(),
                });
                return request_id;
            }
            let _ = uplink_writer
                .request_sender
                .send(UplinkFrame::Request(client_request));
        }
        request_id
    }

    /// Take `session_uptime` from the session's answer to the round trip
    /// request `request_id`, which arrived now.
    fn take_round_trip_uptime(&mut self, request_id: u64, session_uptime: Option<MachineUptime>) {
        if let Some(link_check) = &mut self.link_check {
            link_check.note_round_trip_answer(request_id);
        }
        self.session_answered_at = MachineUptime::read();
        self.session_clock.take_round_trip_answer(
            request_id,
            session_uptime,
            self.session_answered_at,
        );
    }

    /// Take `session_uptime` from the answer to an Attach, which arrived at
    /// `attach_answered_at` on this machine's uptime clock.
    ///
    /// When the session answered last before that more than
    /// [`MAX_INPUT_AGE_DURATION`] earlier, or at a time that is not known, the
    /// input that the paste upload holds is lost
    /// ([`lose_upload_hold`](Self::lose_upload_hold)).
    fn take_attach_uptime(
        &mut self,
        client: &mut Client,
        session_uptime: Option<MachineUptime>,
        attach_answered_at: Option<MachineUptime>,
    ) {
        let previous_answered_at =
            std::mem::replace(&mut self.session_answered_at, attach_answered_at);
        if !is_input_recent(previous_answered_at, attach_answered_at) {
            self.lose_upload_hold(client);
        }
        self.session_clock
            .take_attach_answer(session_uptime, attach_answered_at);
    }

    /// Apply the answer to the Attach of a new link, which the server handed
    /// `transfer_ticket` and admitted as `server_access` states. The typed input
    /// that the session did not take goes up first
    /// ([`send_untaken_inputs`](Self::send_untaken_inputs)), then the input that
    /// a finished paste upload held
    /// ([`note_link_restored`](Self::note_link_restored)), then the input typed
    /// with no link ([`send_offline_hold`](Self::send_offline_hold)). Input that
    /// is too old is lost, and one notice says how much.
    fn take_rejoin_answer(
        &mut self,
        client: &mut Client,
        session_uptime: Option<MachineUptime>,
        attach_answered_at: Option<MachineUptime>,
        last_taken_request_id: Option<u64>,
        server_access: Option<ServerAccess>,
        transfer_ticket: Option<ConnectionToken>,
    ) {
        self.take_attach_uptime(client, session_uptime, attach_answered_at);
        self.send_untaken_inputs(client, last_taken_request_id, MachineUptime::read());
        self.take_server_access(client, server_access);
        self.note_link_restored(client, transfer_ticket);
        self.send_offline_hold(client);
    }

    /// Note that this machine slept for `sleep_duration` while a link stood.
    /// After more than [`MAX_INPUT_AGE_DURATION`], the input that the paste
    /// upload holds is lost, and a notice says how much
    /// ([`report_lost_input`](Self::report_lost_input)).
    fn note_machine_sleep(&mut self, client: &mut Client, sleep_duration: Duration) {
        if sleep_duration > MAX_INPUT_AGE_DURATION {
            self.lose_upload_hold(client);
            self.report_lost_input(client);
        }
    }

    /// Queue one viewer socket stream frame for the writer thread.
    fn send_viewer_socket_frame(
        &mut self,
        viewer_socket_frame: koshi_ipc::viewer_socket_stream::ViewerSocketFrame,
        byte_permit: Option<ViewerSocketBytePermit>,
    ) {
        let Some(uplink_writer) = &self.uplink_writer else {
            return;
        };
        use koshi_ipc::viewer_socket_stream::{build_viewer_socket_frame_head, ViewerSocketFrame};
        let (frame_head, frame_body) = match viewer_socket_frame {
            ViewerSocketFrame::Data {
                viewer_socket_request_id,
                bytes,
            } => (
                build_viewer_socket_frame_head(viewer_socket_request_id, false),
                bytes,
            ),
            ViewerSocketFrame::End {
                viewer_socket_request_id,
            } => (
                build_viewer_socket_frame_head(viewer_socket_request_id, true),
                Vec::new(),
            ),
        };
        let _ = uplink_writer
            .request_sender
            .send(UplinkFrame::ViewerSocketBinary {
                frame_head,
                frame_body,
                byte_permit,
            });
    }

    /// Run the answer check of the link at `current_time`, and send the check
    /// request when it is due. `has_network_changed` says that an address of
    /// this machine changed, or that this machine slept, since the last call.
    /// Returns whether the link is dead ([`LinkCheck`]): `false` for a session
    /// on this machine.
    fn is_link_dead(&mut self, has_network_changed: bool, current_time: Instant) -> bool {
        let round_trip_duration = self.local_echo.get_round_trip_duration();
        let last_written_request_id = self.uplink_writer.as_ref().map_or(0, |uplink_writer| {
            uplink_writer.last_written_request_id.load(Ordering::SeqCst)
        });
        let Some(link_check) = &mut self.link_check else {
            return false;
        };
        if has_network_changed && !link_check.note_network_change(round_trip_duration, current_time)
        {
            tracing::info!("this machine no longer has the address of the link");
            return true;
        }
        match link_check.take_due_step(round_trip_duration, last_written_request_id, current_time) {
            LinkCheckStep::Wait => false,
            LinkCheckStep::SendCheck => {
                self.send_request(IpcRequestKind::MeasureRoundTrip);
                false
            }
            LinkCheckStep::LeaveLink => {
                tracing::info!("the link gave no answer after the network changed");
                true
            }
        }
    }

    /// Close the request queue and wait until its writer thread has written
    /// every queued request and ended, or until `deadline`. Returns whether
    /// the queue drained: `true` when the thread ended by `deadline`, and
    /// `true` at once when no queue is open. A `deadline` already passed waits
    /// for nothing.
    ///
    /// A writer thread still writing at `deadline` runs on with the queue it
    /// holds; the next request this client sends goes nowhere.
    fn drain_request_queue(&mut self, deadline: Instant) -> bool {
        let Some(UplinkWriter {
            request_sender,
            writer_end_receiver,
            ..
        }) = self.uplink_writer.take()
        else {
            return true;
        };
        drop(request_sender);
        let wait_duration = deadline.saturating_duration_since(Instant::now());
        matches!(
            writer_end_receiver.recv_timeout(wait_duration),
            Err(mpsc::RecvTimeoutError::Disconnected)
        )
    }

    /// Name `placement_target` as the client's pane placement preview
    /// (`SetPanePlacementPreview`) when it differs from the target this link
    /// named last. Sends nothing when they are equal.
    fn send_placement_preview_target(
        &mut self,
        placement_target: Option<PanePlacementPreviewTarget>,
    ) {
        if self.sent_placement_preview_target == placement_target {
            return;
        }
        self.send_request(IpcRequestKind::SetPanePlacementPreview { placement_target });
        self.sent_placement_preview_target = placement_target;
    }

    /// Point the uplink at `uplink_writer`, a new connection to the session:
    /// each request the loop sends goes there, and the numbers go on. The
    /// session refused no input on it. The placement
    /// target, the local input mode and the machine-action consent this link
    /// last named become `sent_placement_preview_target`,
    /// `is_sent_viewer_local_input_mode_on` and `sent_viewer_consent`, the
    /// ones the new connection's Attach named, the link has reported no
    /// terminal focus, and no click waits for a link. The action table stays.
    fn start_connection(
        &mut self,
        uplink_writer: UplinkWriter,
        sent_placement_preview_target: Option<PanePlacementPreviewTarget>,
        is_sent_viewer_local_input_mode_on: bool,
        sent_viewer_consent: ViewerConsent,
    ) {
        self.uplink_writer = Some(uplink_writer);
        self.answered_input_refusal_count = 0;
        self.sent_placement_preview_target = sent_placement_preview_target;
        self.is_sent_viewer_local_input_mode_on = is_sent_viewer_local_input_mode_on;
        self.sent_viewer_consent = sent_viewer_consent;
        self.sent_is_terminal_focused = None;
        self.waiting_link_click = None;
        self.local_echo.reset_connection();
    }

    /// Note the session name `mouse_frame` names, when it differs from the
    /// name noted before. `None` changes nothing.
    fn note_session_name(&mut self, mouse_frame: Option<&MouseFrame>) {
        let Some(mouse_frame) = mouse_frame else {
            return;
        };
        if self.session_name != mouse_frame.session_snapshot.session_name {
            self.session_name
                .clone_from(&mouse_frame.session_snapshot.session_name);
        }
    }

    /// Note that the attachment's link to the session ended, and apply it to
    /// the forward worker, the paste upload and the pane downloads. An input
    /// that waits for the answer to the question before an Enter is dropped, as
    /// `[Cancel]` drops it. Input typed from here on is held for the next link
    /// ([`start_offline_hold`](Self::start_offline_hold)).
    fn note_link_lost(&mut self, client: &mut Client) {
        self.is_linked = false;
        self.link_check = None;
        self.answer_send_enter_question(client, false);
        self.start_offline_hold();
        if self.server_label.is_none() {
            self.session_answered_at = MachineUptime::read();
        }
        self.queue_forward_job(forward_worker::ForwardWorkerJob::NoteAttachLinkLost);
        self.note_upload_link_lost(client);
        self.note_download_link_lost();
    }

    /// End the forward link and each transfer connection to the session's
    /// machine at once: the attachment's own link gave no answer after a change
    /// of the network. Each one starts again on the next link, from the bytes
    /// it already moved.
    fn end_silent_connections(&mut self) {
        self.queue_forward_job(forward_worker::ForwardWorkerJob::DropForwardLink);
        self.paste_upload.end_attempt_connection();
        self.pane_download.end_attempt_connections();
    }

    /// Note that the attachment holds a link again, on an attach that the
    /// server handed `transfer_ticket`, add 1 to the link serial, and apply it
    /// to the paste upload and the pane downloads.
    fn note_link_restored(
        &mut self,
        client: &mut Client,
        transfer_ticket: Option<ConnectionToken>,
    ) {
        self.is_linked = true;
        self.link_serial += 1;
        self.set_transfer_ticket(transfer_ticket.clone());
        self.note_forward_link_restored();
        self.note_upload_link_restored(client);
        self.note_download_link_restored(client);
    }

    /// Take `server_access`, the server that admitted the link: name it on
    /// `client`'s tabline, and count to the warning before its access ends. A
    /// `None`, for a session on this machine, changes nothing.
    fn take_server_access(&mut self, client: &mut Client, server_access: Option<ServerAccess>) {
        let Some(ServerAccess {
            server_label,
            access_term,
            admitted_at,
        }) = server_access
        else {
            return;
        };
        client.set_server_label(&server_label);
        self.server_label = Some(server_label);
        if let Some(admitted_at) = admitted_at {
            self.access_end_watch
                .take_access_term(access_term, admitted_at);
        }
    }

    /// Post the warning on `client` that the access to the server ends soon,
    /// when it is due ([`AccessEndWatch::post_due_warning`]).
    fn post_due_access_end_warning(&mut self, client: &mut Client) {
        let Some(server_label) = &self.server_label else {
            return;
        };
        let granted_session_name =
            (!self.can_find_pane_links).then_some(self.session_name.as_str());
        self.access_end_watch
            .post_due_warning(client, server_label, granted_session_name);
    }

    /// Set the transfer ticket the forward worker's start and close
    /// jobs present, beside this link's own ticket.
    fn set_transfer_ticket(&mut self, transfer_ticket: Option<ConnectionToken>) {
        self.transfer_ticket = transfer_ticket.clone();
        *self
            .transfer_ticket_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = transfer_ticket;
    }

    /// Restore the forward carrier on a returned attach link, when the
    /// server handed this attach a ticket. The restore runs as a forward
    /// worker job.
    fn note_forward_link_restored(&mut self) {
        let Some(transfer_ticket) = self.transfer_ticket.clone() else {
            return;
        };
        self.queue_forward_job(forward_worker::ForwardWorkerJob::RestoreLink {
            credential: koshi_ipc::remote_wire::ForwardCredential::TransferTicket(transfer_ticket),
        });
    }

    /// The `localhost` port of this machine that reaches `port` of the
    /// session's machine through a forward of this terminal, for a pane, for
    /// an opened URL or for a detected port.
    fn find_localhost_port(&self, port: u16) -> Option<u16> {
        self.forwarded_port_reader
            .as_ref()
            .and_then(|forwarded_port_reader| forwarded_port_reader.find_localhost_port(port))
    }

    /// Queue `forward_worker_job` on the forward worker thread. With no
    /// worker standing, the job is dropped.
    fn queue_forward_job(&self, forward_worker_job: forward_worker::ForwardWorkerJob) {
        if let Some(forward_job_sender) = &self.forward_job_sender {
            let _ = forward_job_sender.send(forward_worker_job);
        }
    }

    /// Queue an `EndAll` job on the forward worker, and wait for it at
    /// most until `deadline`. Returns whether every forward ended in time:
    /// `true` at once when no worker stands.
    fn end_all_forwards(&mut self, deadline: Instant) -> bool {
        let Some(forward_job_sender) = self.forward_job_sender.take() else {
            return true;
        };
        let (finished_sender, finished_receiver) = mpsc::channel();
        if forward_job_sender
            .send(forward_worker::ForwardWorkerJob::EndAll { finished_sender })
            .is_err()
        {
            return true;
        }
        finished_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }

    /// Queue one forward the session asked this terminal to carry on
    /// the worker thread. The consent this link last sent is rechecked
    /// against the person's config as it stands. `Some(outcome)` is an
    /// answer that settled here; `None` means the worker's report
    /// carries the answer when it arrives.
    fn take_forward_start(
        &mut self,
        home: &Home,
        forward_start_request_id: u64,
        direction: koshi_ipc::forward_stream::ForwardDirection,
        listen_end: koshi_ipc::forward_stream::ForwardListenEnd,
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd,
    ) -> Option<koshi_ipc::protocol::ForwardStartOutcome> {
        use koshi_ipc::protocol::ForwardStartOutcome;
        if !self.sent_viewer_consent.can_server_act_on_viewer {
            return Some(ForwardStartOutcome::Refused {
                message: forward_start_request::REMOTE_ACTIONS_OFF_TEXT.to_string(),
            });
        }
        let Home::Remote {
            saved_server_handle,
        } = home
        else {
            return Some(ForwardStartOutcome::Refused {
                message: "the terminal has no server to forward to".to_string(),
            });
        };
        if self.transfer_ticket.is_none() {
            return Some(ForwardStartOutcome::Refused {
                message: forward_worker::NO_TICKET_TEXT.to_string(),
            });
        }
        if let Err(message) = self.ensure_forward_worker(saved_server_handle) {
            return Some(ForwardStartOutcome::Refused { message });
        }
        self.queue_forward_job(forward_worker::ForwardWorkerJob::StartPaneForward {
            forward_start_request_id,
            direction,
            listen_end,
            connect_end,
        });
        None
    }

    /// Hand the session's whole set of pane listening ports to the forward
    /// worker, when this link's consent allows automatic forwards, and mark
    /// automatic forwarding on. A set that names a port starts the worker
    /// when none stands; an empty set with no worker standing does nothing.
    fn note_pane_listening_ports_received(
        &mut self,
        home: &Home,
        pane_listening_ports: Vec<PaneListeningPort>,
    ) {
        if !self.sent_viewer_consent.should_auto_forward_ports {
            return;
        }
        if self.forward_job_sender.is_none() && pane_listening_ports.is_empty() {
            return;
        }
        let Home::Remote {
            saved_server_handle,
        } = home
        else {
            return;
        };
        if let Err(message) = self.ensure_forward_worker(saved_server_handle) {
            tracing::warn!("automatic forwards cannot start: {message}");
            return;
        }
        self.queue_forward_job(forward_worker::ForwardWorkerJob::SetDesiredPorts {
            desired_ports: pane_listening_ports,
        });
        self.is_automatic_forwarding_on = true;
    }

    /// Stand the carrier and its worker thread, creating the carrier
    /// on the first start. The refusal sentence is the answer's when
    /// the saved server cannot be read or names no fingerprint, or when
    /// this machine has no state folder for the forward port locks. The
    /// worker thread owns the carrier alone.
    fn ensure_forward_worker(
        &mut self,
        saved_server_handle: &SavedServerHandle,
    ) -> Result<(), String> {
        if self.forward_job_sender.is_some() {
            return Ok(());
        }
        let saved_server = saved_server_handle
            .refresh_saved_server()
            .map_err(|lookup_error| lookup_error.to_string())?;
        let server_label = saved_server.get_server_reference().to_string();
        let Some(certificate_fingerprint) = saved_server.certificate_fingerprint else {
            return Err(format!(
                "the saved server at {} has no certificate fingerprint",
                saved_server.server_addresses
            ));
        };
        let Some(port_lock_directory) =
            koshi_link::forward_client::port_lock::resolve_forward_port_lock_directory()
        else {
            return Err("this machine has no state folder for forward port locks".to_string());
        };
        self.install_forward_worker(
            AttachedForwardCarrier::new(
                saved_server_handle.clone(),
                certificate_fingerprint,
                port_lock_directory,
            ),
            server_label,
        );
        Ok(())
    }

    /// Give `carrier` to a new worker thread whose notices name the
    /// session's machine `server_label`. The thread owns the carrier
    /// alone; this link keeps its job queue and the reader of its ports.
    fn install_forward_worker(&mut self, carrier: AttachedForwardCarrier, server_label: String) {
        self.forwarded_port_reader = Some(carrier.build_forwarded_port_reader());
        self.forward_job_sender = Some(forward_worker::spawn_forward_worker(
            carrier,
            server_label,
            Arc::clone(&self.transfer_ticket_slot),
            self.incoming_sender.clone(),
        ));
    }

    /// Apply one forward worker report: a pane forward answer goes to the
    /// session, a notice posts on `client`, and the forwards of an open
    /// request from the connection `current_connection_index` go to
    /// `viewer_open_requests`
    /// ([`ViewerOpenRequests::note_open_forwards_settled`](viewer_open_request::ViewerOpenRequests::note_open_forwards_settled)).
    /// The forwards of an open request from an earlier connection change
    /// nothing. Then each request whose question asks only to forward ports
    /// that this terminal forwards now opens
    /// ([`ViewerOpenRequests::open_requests_of_forwarded_ports`](viewer_open_request::ViewerOpenRequests::open_requests_of_forwarded_ports)).
    fn handle_forward_worker_report(
        &mut self,
        client: &mut Client,
        viewer_open_requests: &mut viewer_open_request::ViewerOpenRequests,
        current_connection_index: u64,
        forward_worker_report: forward_worker::ForwardWorkerReport,
    ) {
        match forward_worker_report {
            forward_worker::ForwardWorkerReport::OpenForwardsSettled {
                open_on_viewer_request_id,
                connection_index,
                forward_refusal_message,
                is_access_denied,
            } => {
                if connection_index == current_connection_index {
                    viewer_open_requests.note_open_forwards_settled(
                        self,
                        client,
                        open_on_viewer_request_id,
                        forward_refusal_message,
                        is_access_denied,
                    );
                }
            }
            forward_worker::ForwardWorkerReport::PaneForwardStartAnswer {
                forward_start_request_id,
                outcome,
            } => {
                self.send_request(IpcRequestKind::ForwardStartAnswer {
                    forward_start_request_id,
                    outcome,
                });
            }
            forward_worker::ForwardWorkerReport::Notice(forward_notice) => {
                post_forward_notice(client, &forward_notice);
            }
        }
        let forwarded_port_reader = self.forwarded_port_reader.clone();
        viewer_open_requests.open_requests_of_forwarded_ports(self, client, |port| {
            forwarded_port_reader
                .as_ref()
                .is_some_and(|port_reader| port_reader.find_localhost_port(port).is_some())
        });
    }

    /// Report whether the client's terminal has keyboard focus
    /// (`TerminalFocus`) when `is_terminal_focused` differs from what this
    /// link reported last. Sends nothing when they are equal.
    fn send_terminal_focus(&mut self, is_terminal_focused: bool) {
        if self.sent_is_terminal_focused == Some(is_terminal_focused) {
            return;
        }
        self.send_request(IpcRequestKind::TerminalFocus {
            is_terminal_focused,
        });
        self.sent_is_terminal_focused = Some(is_terminal_focused);
    }

    /// Say whether the client keeps its keys in a local input mode
    /// (`SetViewerLocalInputMode`) when `is_viewer_local_input_mode_on`
    /// differs from what this link said last. Sends nothing when they are
    /// equal.
    fn send_viewer_local_input_mode(&mut self, is_viewer_local_input_mode_on: bool) {
        if self.is_sent_viewer_local_input_mode_on == is_viewer_local_input_mode_on {
            return;
        }
        self.send_request(IpcRequestKind::SetViewerLocalInputMode {
            is_viewer_local_input_mode_on,
        });
        self.is_sent_viewer_local_input_mode_on = is_viewer_local_input_mode_on;
    }

    /// End the forwards that `viewer_consent` does not allow: every forward of
    /// this terminal when the server may not act on this machine, else the
    /// automatic ones when it may not forward its ports by itself.
    fn end_forwards_without_consent(&mut self, viewer_consent: ViewerConsent) {
        if !viewer_consent.can_server_act_on_viewer {
            self.is_automatic_forwarding_on = false;
            self.queue_forward_job(forward_worker::ForwardWorkerJob::EndForwardsWithoutPermission);
        } else if !viewer_consent.should_auto_forward_ports && self.is_automatic_forwarding_on {
            self.is_automatic_forwarding_on = false;
            self.queue_forward_job(forward_worker::ForwardWorkerJob::StopAutomaticForwards);
        }
    }

    /// End the forwards that `viewer_consent` does not allow
    /// ([`end_forwards_without_consent`](Self::end_forwards_without_consent)),
    /// then say what the session may do on this machine (`SetViewerConsent`)
    /// when `viewer_consent` differs from what this link said last. Sends
    /// nothing when they are equal.
    fn send_viewer_consent(&mut self, viewer_consent: ViewerConsent) {
        self.end_forwards_without_consent(viewer_consent);
        if self.sent_viewer_consent == viewer_consent {
            return;
        }
        self.send_request(IpcRequestKind::SetViewerConsent { viewer_consent });
        self.sent_viewer_consent = viewer_consent;
    }

    /// Queue `command` under `command_id`, issued by `client`'s key binding,
    /// naming `fired_action`, the action the key fired with the move count of
    /// the frame its first chord was read against, or `None` when a mouse
    /// event built the command.
    fn submit_key_binding_command(
        &mut self,
        client: &Client,
        command_id: CommandId,
        command: Command,
        fired_action: Option<&FiredAction>,
    ) {
        let command_envelope = CommandEnvelope::from_parts(
            command_id,
            CommandSource::from_key_binding(client.get_client_id()),
            command,
        );
        self.send_request(IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(command_envelope),
            fired_action: fired_action.cloned(),
        });
    }

    /// Queue focus for the pane picked up by a mouse drag. Picking up `pane-123`
    /// sends focus to `pane-123`.
    fn submit_mouse_focus_pane(&mut self, client: &Client, pane_id: PaneId) {
        let command_envelope = CommandEnvelope::from_parts(
            CommandId::new(),
            CommandSource::from_mouse(client.get_client_id()),
            Command::FocusPane(FocusPaneArgs {
                focus_target: FocusTarget::Pane(pane_id),
                client_id: None,
            }),
        );
        self.send_request(IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(command_envelope),
            fired_action: None,
        });
    }

    /// Send what one viewer-local action, or one mouse event that pane
    /// placement owns, asks of the session. `fired_action` is the action the
    /// key fired, or `None` for a mouse event; the request names it.
    ///
    /// - `FocusPane` sends a mouse `FocusPane` for its pane.
    /// - `SubmitCommand` sends its command under its `command_id`, issued by
    ///   `client`'s key binding.
    /// - `ConfirmPlacement` sends one `ConfirmPanePlacement`.
    /// - `FileUpload` runs its action on the paste upload
    ///   ([`Uplink::run_file_upload_action`]), typed against the move count of
    ///   `fired_action`, or of the newest painted frame for a mouse event.
    /// - `AnswerSendEnterQuestion` answers the question before an Enter
    ///   ([`Uplink::answer_send_enter_question`]).
    /// - `Consumed` sends nothing.
    fn submit_placement_input_action(
        &mut self,
        client: &mut Client,
        placement_input_action: PlacementInputAction,
        fired_action: Option<&FiredAction>,
    ) {
        match placement_input_action {
            PlacementInputAction::FocusPane { pane_id } => {
                self.submit_mouse_focus_pane(client, pane_id);
            }
            PlacementInputAction::SubmitCommand {
                command_id,
                command,
            } => {
                self.submit_key_binding_command(client, command_id, command, fired_action);
            }
            PlacementInputAction::ConfirmPlacement {
                command_id,
                source_pane_id,
                placement_target,
                expected_placed_tab_layout,
            } => {
                self.send_request(IpcRequestKind::ConfirmPanePlacement {
                    command_id,
                    source_pane_id,
                    placement_target,
                    expected_placed_tab_layout: *expected_placed_tab_layout,
                    fired_action: fired_action.cloned(),
                });
            }
            PlacementInputAction::AnswerSendEnterQuestion { should_send } => {
                self.answer_send_enter_question(client, should_send);
            }
            PlacementInputAction::FileUpload { file_upload_action } => {
                let painted_input_pane_moved_by_others_count = match fired_action {
                    Some(fired_action) => fired_action.painted_input_pane_moved_by_others_count,
                    None => client
                        .get_input_read_clock()
                        .get_painted_input_pane_moved_by_others_count(),
                };
                self.run_file_upload_action(
                    client,
                    file_upload_action,
                    painted_input_pane_moved_by_others_count,
                    None,
                );
            }
            PlacementInputAction::Consumed => {}
        }
    }

    /// Resolve `action_reference` against the action table with `client`'s
    /// own new-pane direction and scroll line count, or give the table's
    /// refusal.
    ///
    /// The new-pane direction is this viewer's own setting, so a pane-opening
    /// binding that names no direction already says where the pane goes by the
    /// time the command leaves.
    fn resolve_action_plan(
        &self,
        client: &Client,
        action_reference: &ActionReference,
    ) -> Result<DispatchPlan, ResolveError> {
        resolve_action_with_scroll_line_count(
            action_reference,
            &self.registry,
            client.get_client_config().layout.new_pane_direction,
            client.get_client_config().mouse.scroll_line_count,
        )
    }

    /// Run `action_reference`, which `koshi actions run` asked this viewer to
    /// run, against `mouse_frame`, the frame this terminal last painted, as
    /// its key would run it in the viewer's current mode. Returns `None` when
    /// it ran or already had its result, and the refusal the answer carries
    /// otherwise:
    ///
    /// - an action the table does not hold: [`RejectReason::TargetNotFound`]
    ///   with the table's refusal, such as `action core:frob is not
    ///   registered`;
    /// - an action that builds a session command:
    ///   [`RejectReason::InvalidState`] `core:new-tab builds a session command.
    ///   A viewer runs only viewer-local actions.`;
    /// - an action that reads or writes files on this machine, or answers a
    ///   question ([`Client::resolve_requested_client_action_fit`]):
    ///   [`RejectReason::Unauthorized`] with the fit's sentence;
    /// - an action that does not apply in the viewer's mode
    ///   ([`Client::resolve_requested_client_action_fit`]):
    ///   [`RejectReason::InvalidState`] with the fit's sentence.
    fn run_requested_client_action(
        &mut self,
        client: &mut Client,
        action_reference: &ActionReference,
        mouse_frame: Option<&MouseFrame>,
    ) -> Option<ClientActionRefusal> {
        let client_action_kind = match self.resolve_action_plan(client, action_reference) {
            Ok(DispatchPlan::ClientAction(client_action_kind)) => client_action_kind,
            Ok(DispatchPlan::Command(_)) => {
                return Some(ClientActionRefusal {
                    reject_reason: RejectReason::InvalidState,
                    help: format!(
                        "{action_reference} builds a session command. A viewer runs only viewer-local actions."
                    ),
                })
            }
            Err(resolve_error) => {
                return Some(ClientActionRefusal {
                    reject_reason: RejectReason::TargetNotFound,
                    help: resolve_error.to_string(),
                })
            }
        };
        match client.resolve_requested_client_action_fit(client_action_kind, action_reference) {
            RequestedClientActionFit::Runs => {
                let fired_action = FiredAction {
                    action_reference: action_reference.clone(),
                    painted_input_pane_moved_by_others_count: client
                        .get_input_read_clock()
                        .get_painted_input_pane_moved_by_others_count(),
                };
                self.run_dispatch_plan(
                    client,
                    DispatchPlan::ClientAction(client_action_kind),
                    mouse_frame,
                    &fired_action,
                );
                None
            }
            RequestedClientActionFit::HasItsResult => None,
            RequestedClientActionFit::RunsOnlyFromOwnInput { refusal_help } => {
                Some(ClientActionRefusal {
                    reject_reason: RejectReason::Unauthorized,
                    help: refusal_help,
                })
            }
            RequestedClientActionFit::RunsOnlyIn { refusal_help } => Some(ClientActionRefusal {
                reject_reason: RejectReason::InvalidState,
                help: refusal_help,
            }),
        }
    }

    /// Resolve one fired binding against the action table and run its plan
    /// against `mouse_frame`, the frame this terminal last painted. Returns
    /// [`ControlFlow::Break`] when the plan is [`Command::Quit`], which is
    /// queued like every other session command, and [`ControlFlow::Continue`]
    /// for every other binding.
    ///
    /// A binding that [`refuse_stale_fired_action`] refuses runs nothing and
    /// sends nothing.
    ///
    /// While the paste upload holds input, every binding other than the quit
    /// binding and an action that runs while input is held
    /// ([`is_run_while_input_is_held`]) is held in the upload's hold as
    /// [`build_held_binding`] builds it.
    ///
    /// A lock binding switches `client` to the lock mode it sets at once, as
    /// [`Client::apply_lock_command`] says, and goes up as `SetLockMode` for
    /// that mode under a new command id: `core:toggle-lock` in `Normal` goes
    /// up as `SetLockMode` with `is_locked: true`.
    ///
    /// An input that waits for the answer to the question before an Enter is
    /// dropped first, except by the question's own actions and the keybinding
    /// hint popup's. A binding that writes to a pane goes through the check of
    /// the line ([`Uplink::send_held_input`]). Every other plan runs as
    /// [`Self::run_dispatch_plan`] runs it. An action the table refuses sends
    /// nothing.
    fn submit_bound_action(
        &mut self,
        client: &mut Client,
        fired_action: FiredAction,
        mouse_frame: Option<&MouseFrame>,
    ) -> ControlFlow<()> {
        if refuse_stale_fired_action(client, &fired_action) {
            return ControlFlow::Continue(());
        }
        let Ok(dispatch_plan) = self.resolve_action_plan(client, &fired_action.action_reference)
        else {
            return ControlFlow::Continue(());
        };
        let is_question_kept = matches!(
            &dispatch_plan,
            DispatchPlan::ClientAction(client_action_kind)
                if client_action_kind.is_keybinding_hint_popup_action()
                    || matches!(
                        client_action_kind,
                        ClientActionKind::SendEnter | ClientActionKind::CancelEnter
                    )
        );
        if !is_question_kept {
            self.answer_send_enter_question(client, false);
        }
        let is_run_while_held = match &dispatch_plan {
            DispatchPlan::ClientAction(client_action_kind) => {
                is_run_while_input_is_held(*client_action_kind)
            }
            DispatchPlan::Command(_) => is_quit_dispatch_plan(&dispatch_plan),
        };
        if self.paste_upload.is_holding_input() && !is_run_while_held {
            let held_input = build_held_binding(client, dispatch_plan, fired_action);
            self.hold_upload_input(client, held_input);
            return ControlFlow::Continue(());
        }
        if let Some(lock_mode) = find_lock_mode_set_by(&dispatch_plan, client.get_lock_mode()) {
            let lock_command_id = CommandId::new();
            client.apply_lock_command(lock_command_id, lock_mode);
            self.submit_key_binding_command(
                client,
                lock_command_id,
                build_set_lock_mode_command(lock_mode),
                Some(&fired_action),
            );
            return ControlFlow::Continue(());
        }
        if matches!(&dispatch_plan, DispatchPlan::Command(command) if is_pane_input(command)) {
            client.close_notification_center();
            self.send_held_input(
                client,
                HeldInput::FiredBinding {
                    dispatch_plan,
                    fired_action,
                },
            );
            return ControlFlow::Continue(());
        }
        let is_quit_plan = is_quit_dispatch_plan(&dispatch_plan);
        self.run_dispatch_plan(client, dispatch_plan, mouse_frame, &fired_action);
        if is_quit_plan {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Run `dispatch_plan`, the plan of `fired_action`: close the
    /// notification center ([`Client::close_notification_center`]) and queue
    /// its command under a new command id, issued by `client`'s key binding,
    /// or run its viewer-local action on `client` against `mouse_frame`, the
    /// frame this terminal last painted, and send what that action asks of the
    /// session. Each request names `fired_action`.
    fn run_dispatch_plan(
        &mut self,
        client: &mut Client,
        dispatch_plan: DispatchPlan,
        mouse_frame: Option<&MouseFrame>,
        fired_action: &FiredAction,
    ) {
        match dispatch_plan {
            DispatchPlan::Command(command) => {
                client.close_notification_center();
                self.submit_key_binding_command(
                    client,
                    CommandId::new(),
                    *command,
                    Some(fired_action),
                );
            }
            DispatchPlan::ClientAction(client_action_kind) => {
                let placement_input_action =
                    client.apply_client_action(client_action_kind, mouse_frame);
                self.submit_placement_input_action(
                    client,
                    placement_input_action,
                    Some(fired_action),
                );
            }
        }
    }
}

/// Refuse `fired_action` when its move count is below the move count of the
/// newest frame this viewer wrote
/// ([`InputReadClock::get_painted_input_pane_moved_by_others_count`](crate::input::InputReadClock::get_painted_input_pane_moved_by_others_count)).
/// A refused binding posts one `Warning` in this viewer, such as
/// `core:close-pane: your view changed as you typed`
/// ([`Client::post_command_rejection`] with [`RejectReason::ViewChanged`]).
/// Returns `true` when it refused the binding. Example: the newest frame
/// carries `1`, and `core:close-pane` typed against `0` is refused.
fn refuse_stale_fired_action(client: &mut Client, fired_action: &FiredAction) -> bool {
    if fired_action.painted_input_pane_moved_by_others_count
        >= client
            .get_input_read_clock()
            .get_painted_input_pane_moved_by_others_count()
    {
        return false;
    }
    client.post_command_rejection(
        Some(&fired_action.action_reference),
        RejectReason::ViewChanged,
        None,
        NonZeroU32::MIN,
        SystemTime::now(),
    );
    true
}

/// Whether `dispatch_plan` runs [`Command::Quit`].
fn is_quit_dispatch_plan(dispatch_plan: &DispatchPlan) -> bool {
    matches!(dispatch_plan, DispatchPlan::Command(command) if matches!(**command, Command::Quit(_)))
}

/// The lock mode `dispatch_plan` sets on the client that runs it while that
/// client is in `current_lock_mode`, or `None` when the plan is no lock
/// command for that client. `core:lock` gives `Locked` and `core:unlock` gives
/// `Normal`. `core:toggle-lock` gives `Normal` in `Locked` and `Locked` in
/// every other mode. A lock command that names a client gives `None`.
fn find_lock_mode_set_by(
    dispatch_plan: &DispatchPlan,
    current_lock_mode: LockMode,
) -> Option<LockMode> {
    let DispatchPlan::Command(command) = dispatch_plan else {
        return None;
    };
    match **command {
        Command::SetLockMode(LockModeArgs {
            is_locked: true,
            client_id: None,
        }) => Some(LockMode::Locked),
        Command::SetLockMode(LockModeArgs {
            is_locked: false,
            client_id: None,
        }) => Some(LockMode::Normal),
        Command::ToggleLockMode(ToggleLockModeArgs { client_id: None }) => {
            match current_lock_mode {
                LockMode::Locked => Some(LockMode::Normal),
                _ => Some(LockMode::Locked),
            }
        }
        _ => None,
    }
}

/// The `SetLockMode` command that puts the client that runs it in
/// `lock_mode`: `is_locked` is `true` for `Locked` and `false` for every
/// other mode, and no client is named.
fn build_set_lock_mode_command(lock_mode: LockMode) -> Command {
    Command::SetLockMode(LockModeArgs {
        is_locked: lock_mode == LockMode::Locked,
        client_id: None,
    })
}

/// Where the session this client joins runs.
///
/// One home is picked before the first connection opens. A restart re-enters
/// the session through the same home. A switch keeps the home's machine, and on
/// this machine it takes the user id the switch names.
#[derive(Clone)]
enum Home {
    /// A session on this machine, joined through the endpoint file it
    /// advertises under `runtime_directory`, or through the socket a folder of
    /// the shared directory advertises for it.
    Local {
        /// This user's runtime directory, holding one endpoint file per
        /// session.
        runtime_directory: PathBuf,
        /// The id of another user whose folder of the shared directory
        /// advertises the session: every dial reads that one folder. `None`
        /// names a session of this user's: every dial reads `runtime_directory`
        /// alone.
        owner_user_id: Option<u32>,
    },
    /// A session on another machine, joined through the server serving it.
    Remote {
        /// The saved server this viewer joined through. Every dial, and every
        /// way back an ending prints, reads its record from the saved-server
        /// store at that moment: its name, its addresses, its secret and its
        /// certificate fingerprint.
        saved_server_handle: SavedServerHandle,
    },
}

/// One open connection into a session, past the join.
struct JoinedSession<Reader = FrameReader> {
    /// The frames the session sends, or `()` once a thread reads them.
    reader: Reader,
    /// The frames this client sends.
    writer: FrameWriter,
    /// The token this connection was opened under: on this machine the
    /// session's endpoint token, which changes every time that session binds a
    /// new socket, and on a server the secret that server admitted.
    connection_token: ConnectionToken,
    /// What the session answered to this client's Attach.
    attach_answer: SessionAttachAnswer,
    /// When that answer arrived, on this machine's uptime clock.
    attach_answered_at: Option<MachineUptime>,
    /// The ticket the serving machine handed this attach, which opens its
    /// transfer connections while the attach lives. `None` on a connection to
    /// a session on this machine.
    transfer_ticket: Option<ConnectionToken>,
    /// The exact consent this connection's Attach carried.
    attach_viewer_consent: ViewerConsent,
    /// The address of this machine that the connection leaves from. `None` on
    /// a connection to a session on this machine.
    local_address: Option<SocketAddr>,
    /// The server that admitted this connection. `None` on a connection to a
    /// session on this machine.
    server_access: Option<ServerAccess>,
}

/// The server that admitted one connection, and how long its access lasts.
struct ServerAccess {
    /// The server's name, else its first address, as its record held it at the
    /// dial ([`remote_client::format_saved_server_label`]).
    server_label: String,
    /// How long the access still worked at `admitted_at`, or `None` for access
    /// with no end.
    access_term: Option<AccessTerm>,
    /// When the server admitted the connection, on this machine's uptime clock.
    admitted_at: Option<MachineUptime>,
}

/// What a session answered to this client's Attach.
#[derive(Debug, PartialEq, Eq)]
struct SessionAttachAnswer {
    /// The client the server minted for this terminal.
    client_id: ClientId,
    /// The session the server says that client joined.
    session_id: SessionId,
    /// The secret this attach minted, presented on the next attach to get this
    /// attach's view back. `None` from a session server that mints none.
    resume_token: Option<ConnectionToken>,
    /// The session's notification queue.
    notification_queue: NotificationQueue,
    /// Every pane the session holds, each with whether it waits for a person.
    held_panes: Vec<HeldPane>,
    /// Where the session says this client connected from.
    client_origin: ClientOrigin,
    /// The system the session says it runs on.
    session_os_family: OsFamily,
    /// The number of the last input the session took from the client this
    /// attach got back, or `None` when the session has no record of one.
    last_taken_request_id: Option<u64>,
    /// The uptime of the session's machine when it answered.
    session_uptime: Option<MachineUptime>,
}

/// Resolve what the user typed to one running session, through
/// [`resolve_local_session_target`].
///
/// `selector` is a `session-<uuid>` id, a bare UUID, a session display name,
/// or `<user id>/<session id>`. `None` picks one from the sessions running for
/// this user and the sessions `shared_sessions_base_directory` advertises
/// instead: nothing running is a failure, one session is taken straight away,
/// and more than one is printed as a numbered list to answer on stdin.
fn resolve_session(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    selector: Option<&str>,
) -> Result<(SessionId, Option<u32>), CliError> {
    let selector = match selector {
        Some(selector) => selector.to_string(),
        // No remote rows are offered, so every place is a local one.
        None => match select_session(
            runtime_directory,
            shared_sessions_base_directory,
            Vec::new(),
        )? {
            SessionSelection::Local(selector) => selector,
            SessionSelection::Remote(remote_row_index) => {
                unreachable!(
                    "a listing offered no remote rows and settled on place {remote_row_index}"
                )
            }
        },
    };
    resolve_local_session_target(runtime_directory, shared_sessions_base_directory, &selector)
}

/// The running session `selector` names on this machine, and the user id whose
/// folder of the shared directory advertises it.
///
/// A `selector` such as `1001/session-<uuid>` is read by
/// [`parse_owned_session_id`], and
/// [`load_session_endpoint`](ipc_client::load_session_endpoint) finds that
/// session in the folder of user `1001` alone: the answer carries `Some(1001)`.
/// Every other `selector` is a `session-<uuid>` id, a bare UUID, or a session
/// display name that [`lookup_session_address`] asks the router for. The
/// answer carries the user id whose folder of `shared_sessions_base_directory`
/// advertises that session, as `ipc_client::find_foreign_session_advertisement`
/// finds it, and `None` for a session of this user's. On Windows it always
/// carries `None`.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a `selector` with a `/` that is not
/// `<user id>/session-<uuid>`. Every error of
/// [`load_session_endpoint`](ipc_client::load_session_endpoint), of
/// [`lookup_session_address`], and of
/// `ipc_client::find_foreign_session_advertisement`.
fn resolve_local_session_target(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    selector: &str,
) -> Result<(SessionId, Option<u32>), CliError> {
    let owned_session_id =
        parse_owned_session_id(selector).map_err(|detail| CliError::InvalidArgs { detail })?;
    match owned_session_id {
        Some(owned_session_id) => {
            ipc_client::load_session_endpoint(
                runtime_directory,
                shared_sessions_base_directory,
                owned_session_id.session_id,
                Some(owned_session_id.owner_user_id),
            )?;
            Ok((
                owned_session_id.session_id,
                Some(owned_session_id.owner_user_id),
            ))
        }
        None => {
            let session_id = lookup_session_address(runtime_directory, selector)?.session_id;
            #[cfg(unix)]
            let owner_user_id = match shared_sessions_base_directory {
                Some(shared_sessions_base_directory) => {
                    ipc_client::find_foreign_session_advertisement(
                        shared_sessions_base_directory,
                        runtime_directory,
                        session_id,
                        None,
                    )?
                    .map(|foreign_session_advertisement| {
                        foreign_session_advertisement.owner_user_id
                    })
                }
                None => None,
            };
            #[cfg(windows)]
            let owner_user_id: Option<u32> = None;
            Ok((session_id, owner_user_id))
        }
    }
}

/// Join a running session in this terminal as a new client.
///
/// `selector` is a `session-<uuid>` id, a bare UUID, a session display name,
/// or `<user id>/<session id>`: `1001/session-<uuid>` names that session in the
/// folder of user `1001` of the shared directory. `None` picks one from the
/// sessions running for this user and the sessions on every saved server that
/// answered: no session running anywhere is a failure, exactly one session on
/// this machine is taken straight away, and anything else — several sessions,
/// or one session on a saved server — is printed as a numbered list to answer
/// on stdin.
///
/// `loaded_app_config` is the `koshi.kdl` the caller read at this process's
/// start. Its layer names the shared directory, and the first attachment runs
/// on it.
///
/// With a `selector`, the first attach asks for the client that
/// `KOSHI_REJOIN_CLIENT_ID` and `KOSHI_REJOIN_TOKEN` name
/// ([`RejoinClaim::from_env`]). Variables that do not read log one warning, with
/// the read error, to the log of the session, and the attach takes a new
/// client. Example: a client whose session restarted into another build runs
/// `koshi join session-<uuid>` with both set, and comes back as the same
/// client while the session holds its record.
pub fn attach_selected_session(
    selector: Option<&str>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let config_directory = koshi_paths::resolve_config_directory();
    let Some(selector) = selector else {
        return attach_selected_session_from_listing(
            runtime_directory,
            config_directory.as_deref(),
            loaded_app_config,
        );
    };
    let rejoin_claim_reading = RejoinClaim::from_env();
    let (session_id, owner_user_id) = resolve_local_session_target(
        &runtime_directory,
        resolve_shared_sessions_base_directory_for_layer(loaded_app_config.find_app_config_layer())
            .as_deref(),
        selector,
    )?;
    attach_home(
        Home::Local {
            runtime_directory,
            owner_user_id,
        },
        SessionSelector::SessionId(session_id),
        config_directory.as_deref(),
        loaded_app_config,
        rejoin_claim_reading,
        None,
    )
}

/// Bring this terminal back to a session on another machine after a restart into
/// another koshi build.
///
/// `server_addresses_text` is the addresses of a saved server, separated by
/// commas, and the attachment follows the saved server that holds any of them.
/// When several do, it is the one with the fingerprint that
/// `KOSHI_REJOIN_CERTIFICATE_FINGERPRINT` holds. `selector` names the session.
/// The first attach asks for the client that `rejoin_claim` names. A dial that
/// reaches no address, and one that meets a server or a session of an older
/// release, goes out again: after 2 seconds, then 4, 8, and 8, for up to 120
/// seconds, and for up to 30 seconds with an older release.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_addresses_text` is not a
/// [`ServerAddresses`], and what ends the attachment.
pub fn return_to_remote_session(
    server_addresses_text: &str,
    selector: &str,
    loaded_app_config: LoadedAppConfig,
    rejoin_claim: RejoinClaim,
) -> Result<(), CliError> {
    let server_addresses = ServerAddresses::try_from(
        server_addresses_text
            .split(',')
            .map(str::to_string)
            .collect::<Vec<_>>(),
    )
    .map_err(|addresses_error| CliError::InvalidArgs {
        detail: addresses_error.to_string(),
    })?;
    attach_home(
        Home::Remote {
            saved_server_handle: SavedServerHandle::from_user_store(
                server_addresses,
                read_rejoin_certificate_fingerprint(),
            )?,
        },
        build_session_selector(selector),
        koshi_paths::resolve_config_directory().as_deref(),
        loaded_app_config,
        Ok(Some(rejoin_claim)),
        None,
    )
}

/// How a join of a session on a saved server ended.
#[derive(Debug)]
pub enum RemoteJoinEnd {
    /// The terminal joined a session and left it.
    Left,
    /// The person picked the row for a new session in the numbered list. It
    /// holds the config the join was given, for the attachment to the new
    /// session.
    NewSessionPicked(LoadedAppConfig),
    /// The server runs no session and this machine can start one. It holds the
    /// config the join was given.
    NoSessionRuns(LoadedAppConfig),
}

/// Join the session `session_id` that `saved_server` just started, over
/// `remote_link`, the connection that asked for the start. The attachment after
/// a restart or a dropped link dials its own connection.
///
/// # Errors
/// What ends the attachment.
pub fn attach_started_session(
    remote_link: RemoteLink,
    saved_server: SavedServer,
    session_id: SessionId,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    attach_home(
        Home::Remote {
            saved_server_handle: SavedServerHandle::from_user_store(
                saved_server.server_addresses.clone(),
                saved_server.certificate_fingerprint.clone(),
            )?,
        },
        SessionSelector::SessionId(session_id),
        koshi_paths::resolve_config_directory().as_deref(),
        loaded_app_config,
        Ok(None),
        Some((remote_link, saved_server)),
    )
}

/// Join a session on `saved_server` in this terminal. `server_connection` is an
/// open connection to it, from [`connect_for_listing`]. It carries one listing at
/// most, and the attachment dials its own.
///
/// `selector` is a `session-<uuid>` id, a bare UUID, or a session display name,
/// and the server resolves it against the sessions this machine's secret
/// reaches. `None` lists those sessions instead: one is taken straight away,
/// and more than one is printed as a numbered list to answer on stdin, with a
/// last row for a new session when this machine can start one.
/// `server_reference` names the server in that list. Nothing here creates a
/// session: a pick of the new row and a server that runs none are
/// [`RemoteJoinEnd`] values.
///
/// `loaded_app_config` is the `koshi.kdl` the caller read at this process's
/// start. The first attachment runs on it. `rejoin_claim_reading` is what
/// [`RejoinClaim::from_env`] gave. Variables that do not read log one warning, and
/// the attach takes a new client.
///
/// # Errors
/// What [`remote_client::build_no_session_error`] gives when the server runs no
/// session that this secret reaches, and this machine cannot start one or a
/// session there did not answer. What ends the attachment.
pub fn attach_remote_session(
    mut server_connection: RemoteLink,
    saved_server: SavedServer,
    server_reference: &str,
    selector: Option<&str>,
    loaded_app_config: LoadedAppConfig,
    rejoin_claim_reading: Result<Option<RejoinClaim>, CliError>,
) -> Result<RemoteJoinEnd, CliError> {
    let session_selector = match selector {
        Some(selector) => build_session_selector(selector),
        None => {
            let remote_session_listing =
                remote_client::list_remote_sessions(&mut server_connection)?;
            match select_remote_session(server_reference, &remote_session_listing)? {
                RemotePick::Session(session_selector) => session_selector,
                RemotePick::NewSession => {
                    return Ok(RemoteJoinEnd::NewSessionPicked(loaded_app_config))
                }
                RemotePick::NoneRuns => return Ok(RemoteJoinEnd::NoSessionRuns(loaded_app_config)),
            }
        }
    };
    // The attachment dials its own connection, so this one is finished with.
    drop(server_connection);
    attach_home(
        Home::Remote {
            saved_server_handle: SavedServerHandle::from_user_store(
                saved_server.server_addresses,
                saved_server.certificate_fingerprint,
            )?,
        },
        session_selector,
        koshi_paths::resolve_config_directory().as_deref(),
        loaded_app_config,
        rejoin_claim_reading,
        None,
    )?;
    Ok(RemoteJoinEnd::Left)
}

/// Connect to `saved_server`, for a listing of its sessions, as [`remote_client::connect_saved_server`] states. A progress line
/// on standard error names the stage of the dial.
///
/// # Errors
/// What [`remote_client::connect_saved_server`] gives.
pub fn connect_for_listing(
    saved_server: &SavedServer,
) -> Result<(RemoteLink, SavedServer), DialError> {
    let mut dial_progress_line = ProgressLine::from_stderr();
    remote_client::connect_saved_server(
        saved_server,
        Some(remote_client::REPLY_TIMEOUT_DURATION),
        None,
        Some(&mut dial_progress_line),
    )
}

/// Join a session on `joined_server`, a saved server that just let this machine
/// in, in this terminal, as [`attach_remote_session`] does with `selector`.
/// Returns once the terminal has left the session, and with no session joined
/// as that function does.
///
/// A `selector` goes to the server with no listing before it. With `None`, the
/// sessions are listed first.
///
/// # Errors
/// Those of [`attach_remote_session`], and with no `selector` those of
/// [`connect_for_listing`].
pub fn attach_joined_server(
    joined_server: SavedServer,
    selector: Option<&str>,
    loaded_app_config: LoadedAppConfig,
) -> Result<RemoteJoinEnd, CliError> {
    let session_selector = match selector {
        Some(selector) => build_session_selector(selector),
        None => {
            let (mut server_connection, _) = connect_for_listing(&joined_server)?;
            let remote_session_listing =
                remote_client::list_remote_sessions(&mut server_connection)?;
            drop(server_connection);
            match select_remote_session(
                &remote_client::format_saved_server_label(&joined_server),
                &remote_session_listing,
            )? {
                RemotePick::Session(session_selector) => session_selector,
                RemotePick::NewSession => {
                    return Ok(RemoteJoinEnd::NewSessionPicked(loaded_app_config))
                }
                RemotePick::NoneRuns => return Ok(RemoteJoinEnd::NoSessionRuns(loaded_app_config)),
            }
        }
    };
    attach_home(
        Home::Remote {
            saved_server_handle: SavedServerHandle::from_user_store(
                joined_server.server_addresses,
                joined_server.certificate_fingerprint,
            )?,
        },
        session_selector,
        koshi_paths::resolve_config_directory().as_deref(),
        loaded_app_config,
        Ok(None),
        None,
    )?;
    Ok(RemoteJoinEnd::Left)
}

/// Join the session a bare `koshi join` picks, from this user's own sessions
/// and the sessions on every saved server that answered.
///
/// The saved servers are asked through
/// [`list_saved_server_session_rows`](remote_client::list_saved_server_session_rows),
/// which prints one stderr line for each server whose sessions it does not
/// list, such as a server that refused or did not answer. A picked remote row
/// is joined through the saved server that listed it, which presents the
/// secret it holds.
///
/// `loaded_app_config` is the `koshi.kdl` read at this process's start. Its
/// layer names the shared directory other users' sessions are listed from,
/// and the first attachment runs on it. `config_directory` holds the config
/// files every attachment reads.
fn attach_selected_session_from_listing(
    runtime_directory: PathBuf,
    config_directory: Option<&Path>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let saved_server_sessions = remote_client::list_saved_server_session_rows();
    let reachable_session_rows = &saved_server_sessions.session_rows;
    let remote_session_rows = reachable_session_rows
        .iter()
        .map(|(server_label, remote_session_row)| {
            SessionRow::from_remote_row(remote_session_row, server_label.clone())
        })
        .collect();
    let shared_sessions_base_directory =
        resolve_shared_sessions_base_directory_for_layer(loaded_app_config.find_app_config_layer());
    let session_selection = select_session(
        &runtime_directory,
        shared_sessions_base_directory.as_deref(),
        remote_session_rows,
    )
    .map_err(|selection_error| match selection_error {
        CliError::NoSessions => {
            build_no_local_session_error(&saved_server_sessions.startable_server_labels)
        }
        selection_error => selection_error,
    })?;
    let (server_label, selected_session_row) = match session_selection {
        SessionSelection::Local(selector) => {
            let (session_id, owner_user_id) = resolve_local_session_target(
                &runtime_directory,
                shared_sessions_base_directory.as_deref(),
                &selector,
            )?;
            return attach_home(
                Home::Local {
                    runtime_directory,
                    owner_user_id,
                },
                SessionSelector::SessionId(session_id),
                config_directory,
                loaded_app_config,
                Ok(None),
                None,
            );
        }
        SessionSelection::Remote(remote_session_index) => {
            &reachable_session_rows[remote_session_index]
        }
    };
    let saved_server = remote_client::resolve_server(server_label)?;
    attach_home(
        Home::Remote {
            saved_server_handle: SavedServerHandle::from_user_store(
                saved_server.server_addresses,
                saved_server.certificate_fingerprint,
            )?,
        },
        SessionSelector::SessionId(selected_session_row.session_id),
        config_directory,
        loaded_app_config,
        Ok(None),
        None,
    )
}

/// What a person picked from the sessions of a server.
enum RemotePick {
    /// This session.
    Session(SessionSelector),
    /// A new session on that server.
    NewSession,
    /// The server runs none and this machine can start one.
    NoneRuns,
}

/// The failure of a bare `koshi join` that found no session: it names
/// `koshi --remote <server>` for each server that can start one, and is
/// [`CliError::NoSessions`] when none can.
fn build_no_local_session_error(startable_server_labels: &[String]) -> CliError {
    if startable_server_labels.is_empty() {
        return CliError::NoSessions;
    }
    let start_commands: Vec<String> = startable_server_labels
        .iter()
        .map(|server_label| {
            format!(
                "`koshi --remote {}`",
                remote_client::format_join_arguments(server_label, None)
            )
        })
        .collect();
    CliError::RemoteSessionNotRunning {
        detail: format!(
            "{} To start one on a saved server, run {}.",
            koshi_core::notification::end_sentence(&CliError::NoSessions.to_string()),
            start_commands.join(" or ")
        ),
    }
}

/// The session a `koshi join --remote <server>` with no session named joins,
/// picked from the sessions that server's secret reaches.
///
/// One row is the answer on its own; more than one is printed and the number
/// typed on stdin picks the row, with a last row `new session on <server>`
/// when the secret reaches the whole machine. No row gives
/// [`RemotePick::NoneRuns`] for such a secret when every session answered. This
/// runs before the terminal enters raw mode,
/// so the prompt is a plain stdin read.
///
/// # Errors
/// What [`remote_client::build_no_session_error`] gives when
/// `remote_session_listing` holds no session.
fn select_remote_session(
    server_label: &str,
    remote_session_listing: &RemoteSessionListing,
) -> Result<RemotePick, CliError> {
    if remote_session_listing.session_rows.is_empty() {
        if remote_session_listing.has_whole_machine_grant
            && remote_session_listing.unanswered_session_count == 0
        {
            return Ok(RemotePick::NoneRuns);
        }
        return Err(remote_client::build_no_session_error(
            server_label,
            None,
            remote_session_listing,
        ));
    }
    if let Some(unanswered_session_note) = remote_client::format_unanswered_session_note(
        server_label,
        remote_session_listing.unanswered_session_count,
    ) {
        eprintln!("koshi: {unanswered_session_note}");
    }
    let listed_session_rows: Vec<SessionRow> = remote_session_listing
        .session_rows
        .iter()
        .map(|remote_session_row| {
            SessionRow::from_session(
                remote_session_row.session_id,
                &remote_session_row.session_name,
                Some(server_label.to_string()),
            )
        })
        .collect();
    if listed_session_rows.len() > 1 && remote_session_listing.has_whole_machine_grant {
        let new_session_row = format!("new session on {server_label}");
        let selection_line =
            prompt_for_session_selection(&listed_session_rows, Some(&new_session_row))?;
        let selected_row_index =
            parse_session_selection(listed_session_rows.len() + 1, &selection_line)?;
        return Ok(listed_session_rows
            .get(selected_row_index)
            .map_or(RemotePick::NewSession, |session_row| {
                RemotePick::Session(SessionSelector::SessionId(session_row.session_id))
            }));
    }
    let selected_session_row_index = select_session_index(&listed_session_rows)?;
    Ok(RemotePick::Session(SessionSelector::SessionId(
        listed_session_rows[selected_session_row_index].session_id,
    )))
}

/// Ask the session this CLI runs inside to move its own client to another
/// session.
///
/// `selector` names the session to move to: a `session-<uuid>` id, a bare
/// UUID, a session display name, or `<user id>/<session id>`, and `None` picks
/// one from the sessions running for this user. A session on another machine
/// is never offered. The session moves the client this terminal already holds.
/// `app_config_layer` is the `koshi.kdl` layer the caller read at this
/// process's start, which names the shared directory.
pub fn switch_in_session(
    session_context: &InSessionContext,
    selector: Option<&str>,
    app_config_layer: Option<&PartialKoshiConfig>,
) -> Result<CommandResult, CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let shared_sessions_base_directory =
        resolve_shared_sessions_base_directory_for_layer(app_config_layer);
    let (session_id, owner_user_id) = resolve_session(
        &runtime_directory,
        shared_sessions_base_directory.as_deref(),
        selector,
    )?;
    // A session of another user has no address in this runtime directory.
    let session_name = match owner_user_id {
        None => lookup_session_address(&runtime_directory, &session_id.to_string())
            .ok()
            .map(|session_address| session_address.session_name),
        Some(_) => None,
    };
    ipc_client::submit_in_session_command(
        session_context,
        Command::SwitchSession(SwitchSessionArgs {
            client_id: None,
            target: SwitchTarget::Session {
                session_id,
                owner_user_id,
                session_name,
            },
        }),
    )
}

/// Ask the session of `session_context` to move the terminal of the client that
/// typed the command to `session_argument` on the saved server
/// `server_reference`, or to that server's only session. The viewer of that
/// client asks its person before it dials, and looks `server_reference` up in
/// its own saved servers. The answer is the same for every
/// `server_reference`.
///
/// # Errors
/// What [`switch_in_session`] returns for a command the session cannot take.
pub fn switch_in_session_to_saved_server(
    session_context: &InSessionContext,
    server_reference: &str,
    session_argument: Option<&str>,
) -> Result<CommandResult, CliError> {
    ipc_client::submit_in_session_command(
        session_context,
        Command::SwitchSession(SwitchSessionArgs {
            client_id: None,
            target: SwitchTarget::SavedServer {
                server_reference: server_reference.to_string(),
                session_argument: session_argument.map(str::to_string),
            },
        }),
    )
}

/// Join the session `session_id` names and run until this client detaches, the
/// session ends, the connection breaks, or the session moves this client to
/// another session, in which case this attaches there and keeps running.
///
/// Paints every frame the session composes for this terminal and sends this
/// terminal's keys, mouse and resizes back. A broken connection reports the
/// cause and how to reattach, and exits non-zero; the other endings print what
/// happened and exit zero.
///
/// `session_id` names a session of this user's, found in `runtime_directory`
/// alone. `loaded_app_config` is the `koshi.kdl` read at this process's
/// start, and the first attachment runs on it. `config_directory` holds the
/// config files every attachment reads; `None` attaches with the built-in
/// config.
pub(crate) fn attach_session(
    runtime_directory: &Path,
    config_directory: Option<&Path>,
    session_id: SessionId,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    ipc_client::load_session_endpoint(runtime_directory, None, session_id, None)?;
    attach_home(
        Home::Local {
            runtime_directory: runtime_directory.to_path_buf(),
            owner_user_id: None,
        },
        SessionSelector::SessionId(session_id),
        config_directory,
        loaded_app_config,
        Ok(None),
        None,
    )
}

/// Install the log subscriber of session `session_id` for this process, on the
/// terms the `logging` section of `app_config_layer` sets
/// ([`initialize_tracing`](koshi_observability::logging::initialize_tracing)).
/// A process that already has a subscriber keeps it.
pub(crate) fn initialize_session_log(
    app_config_layer: Option<&PartialKoshiConfig>,
    session_id: SessionId,
) {
    let _ = koshi_observability::logging::initialize_tracing(
        koshi_link::config::build_logging_parameters(
            app_config_layer,
            koshi_observability::logging::LogFileOwner::Session { session_id },
        ),
    );
}

/// Join the session `session_selector` names in `home` and run until nothing moves this
/// client on.
///
/// A session that moves this client to another one is attached to next, on the
/// same machine. A client on this machine dials the next session with the user
/// id the move names, as [`Home::Local`] states. A client on a server dials
/// that server again with the next session's id alone, so the certificate, the
/// secret and the scope are all checked again before the next session paints
/// anything.
///
/// The path this program was started from, as
/// [`resolve_program_path`](koshi_host::program_path::resolve_program_path)
/// reads it, is read once, here, before the first attachment. `None` when the
/// platform cannot report it. `config_directory` is handed to every
/// attachment.
///
/// The first attachment runs on `loaded_app_config`, the `koshi.kdl` read at
/// this process's start. Every attachment after the first reads `koshi.kdl` in
/// `config_directory` again when it starts.
///
/// A `session_selector` that names a session id installs the log subscriber of
/// that session before the first dial ([`initialize_session_log`]).
///
/// The first attachment asks for the client `rejoin_claim_reading` names.
/// Every attachment after the first asks for none. An `Err` logs one warning
/// that carries the error, and the first attachment asks for no client.
///
/// `opened_connection` is a connection to the server of `home` that the first
/// attachment dials with in place of a new one.
fn attach_home(
    home: Home,
    session_selector: SessionSelector,
    config_directory: Option<&Path>,
    loaded_app_config: LoadedAppConfig,
    rejoin_claim_reading: Result<Option<RejoinClaim>, CliError>,
    opened_connection: Option<(RemoteLink, SavedServer)>,
) -> Result<(), CliError> {
    if let SessionSelector::SessionId(session_id) = session_selector {
        initialize_session_log(loaded_app_config.find_app_config_layer(), session_id);
    }
    let rejoin_claim = match rejoin_claim_reading {
        Ok(rejoin_claim) => rejoin_claim,
        Err(rejoin_claim_error) => {
            tracing::warn!(
                %rejoin_claim_error,
                "the client to come back as could not be read; this attach takes a new client"
            );
            None
        }
    };
    let client_executable_watch =
        koshi_host::program_path::resolve_program_path()
            .ok()
            .map(|client_executable_path| {
                ExecutableWatch::from_executable_path(
                    client_executable_path,
                    env!("CARGO_PKG_VERSION"),
                )
            });
    attach_terminal(
        home,
        &session_selector,
        rejoin_claim.as_ref(),
        client_executable_watch.as_ref(),
        config_directory,
        loaded_app_config,
        opened_connection,
    )
}

/// Join the session `session_selector` names in `home` and show it in this
/// terminal, then each session this terminal moves to, until one ends the
/// attachment for another reason.
///
/// The terminal enters raw mode for its capability probe, then enters the
/// alternate screen after the first Attach succeeds. It stays there across
/// every move, and this call leaves both states before it returns. A terminal
/// that cannot be set up after the session accepted the client returns the
/// error, and the connection sends `Leaving` with `is_returning` `true` before
/// it closes: the session keeps running.
///
/// The keys of this terminal go through one [`session_move::InputRelay`], and
/// every attachment draws on one [`Screen`].
///
/// A session that replaces its own process image is handled inside its
/// attachment: the client comes back as the same client — on the session's new
/// socket on this machine, and through a fresh dial of the server otherwise —
/// and the terminal keeps every mode it is in, so nothing on the screen
/// flickers.
///
/// `rejoin_claim` names the client the first dial asks for ([`dial_session`]).
/// A session that answers with another client logs one warning, and the
/// attachment goes on as that client.
///
/// Once a session is joined, its log subscriber is installed
/// ([`initialize_session_log`]). The config warnings and the warning above are
/// logged after it.
///
/// `client_executable_watch` watches the path this program was started from,
/// which [`report_attachment_ending`] runs `koshi join` from when the session
/// restarted into a build that refused this client's protocol version, and when
/// a server refused this build and the path holds another program file.
///
/// The first attachment runs on `loaded_app_config`, the `koshi.kdl` already
/// read for it, and on the theme it names and the `keybinding.kdl` read here
/// from `config_directory`. A move reads them again. While an attachment runs,
/// those files are read again each time one changes
/// ([`viewer_config_watch::start_viewer_config_watch`]). A watch that cannot
/// start posts one `Warning` naming why.
fn attach_terminal(
    mut home: Home,
    session_selector: &SessionSelector,
    rejoin_claim: Option<&RejoinClaim>,
    client_executable_watch: Option<&ExecutableWatch>,
    config_directory: Option<&Path>,
    loaded_app_config: LoadedAppConfig,
    opened_connection: Option<(RemoteLink, SavedServer)>,
) -> Result<(), CliError> {
    let viewer_config_reading = read_viewer_config_files(config_directory, loaded_app_config, None);
    let client_config = koshi_link::config::resolve_client_config(
        viewer_config_reading
            .find_startup_app_config_layer()
            .cloned(),
    );
    let mut terminal_owner =
        terminal::TerminalOwner::open_terminal_owner(client_config.supports_image_protocols)
            .map_err(|detail| CliError::Runtime { detail })?;
    let graphics_support = terminal_owner.get_graphics_support();
    let attach_settings = AttachSettings {
        graphics_support,
        max_frames_per_second: client_config.max_frames_per_second,
    };
    let mut cell_size_query = terminal_owner.build_cell_size_query();
    let shared_sessions_base_directory = resolve_shared_sessions_base_directory_for_layer(
        viewer_config_reading.find_startup_app_config_layer(),
    );
    let joined_session = dial_session(
        &home,
        session_selector,
        rejoin_claim,
        attach_settings,
        cell_size_query.get_current_cell_size(),
        shared_sessions_base_directory.as_deref(),
        client_config.remote_link_timeout_ms,
        &client_config.remote_servers,
        client_config.notifications.should_show_system_notifications,
        opened_connection,
        true,
        None,
    )?;
    let mut client_id = joined_session.attach_answer.client_id;
    initialize_session_log(
        viewer_config_reading.find_startup_app_config_layer(),
        joined_session.attach_answer.session_id,
    );
    if let Some(rejoin_claim) =
        rejoin_claim.filter(|rejoin_claim| rejoin_claim.client_id != client_id)
    {
        tracing::warn!(
            claimed_client_id = %rejoin_claim.client_id,
            minted_client_id = %client_id,
            "the session did not hand this client back; this viewer goes on as the new client it minted"
        );
    }
    // Until the terminal is set up, the guard holds the join: a return before
    // that sends `Leaving` with `is_returning` `true` and closes the connection.
    let joined_session_guard = JoinedSessionGuard::from_joined_session(joined_session);

    // After the session accepts the client, the terminal changes mode. The
    // cleanup hooks undo every mode this function sets. The panic hook runs the
    // same hooks: an unwinding panic restores the terminal and then writes a
    // crash report into the data directory.
    let terminal_cleanup_guard = TerminalCleanupGuard::new();
    terminal_owner.register_terminal_restore(&terminal_cleanup_guard);
    let _panic_guard = install_panic_hook(
        &terminal_cleanup_guard,
        koshi_paths::resolve_data_directory(),
    );

    let mut arrived_session = session_move::ArrivedSession::from_joined_session(
        joined_session_guard.release_joined_session(),
    );
    let input_relay = session_move::InputRelay::start(arrived_session.incoming_sender.clone());
    // A terminal that closes, or a termination signal, ends the attachment as
    // `TerminalGone`, whose last request says this viewer does not return.
    // With no watch, either one ends the process at once.
    let terminal_close_watch =
        match TerminalCloseWatch::start_terminal_close_watch(input_relay.get_input_sender()) {
            Ok(terminal_close_watch) => terminal_close_watch,
            Err(watch_error) => {
                tracing::warn!(%watch_error, "could not watch for this terminal closing");
                None
            }
        };
    let should_read_input = io::stdin().is_tty();
    let input_read_clock = terminal_owner.get_input_read_clock();
    terminal_owner
        .activate_terminal(input_relay.get_input_sender(), client_id, should_read_input)
        .map_err(|activation_detail| CliError::Runtime {
            detail: activation_detail,
        })?;
    if !should_read_input {
        tracing::info!("standard input is not a terminal, so this client reads no keys");
    }

    // Every frame is drawn at the client's viewport size, read here and on
    // each resize event. A terminal that reports no size, which is what a
    // `koshi join` with redirected output finds, draws at
    // [`FALLBACK_VIEWPORT`], the size this client told the session it has.
    let frame_output = terminal::TerminalOutput::from_terminal_sink(Box::new(io::stdout()));
    let viewport_size = get_terminal_viewport_size();
    let paint_driver = terminal::PaintDriver::from_backend(
        terminal::TerminalOutputBackend::from_terminal_output(&frame_output),
        viewport_size,
    );
    // The image output reports to the channel of the attachment on the screen.
    let image_output_ready_sender = Arc::new(std::sync::Mutex::new(
        arrived_session.incoming_sender.clone(),
    ));
    let shown_image_output_ready_sender = Arc::clone(&image_output_ready_sender);
    let mut screen = Screen::with_graphics_support(
        paint_driver,
        frame_output,
        viewport_size,
        graphics_support,
        cell_size_query.get_current_cell_size(),
        Arc::new(move || {
            let _ = shown_image_output_ready_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_send(Incoming::ImageOutputReady);
        }),
    );
    let mut terminal_writer = io::stdout();
    let mut viewer_config_reading = viewer_config_reading;
    let mut move_notices: Vec<String> = Vec::new();
    // `Some` once this terminal moved: what the left attachment knew of the
    // terminal's focus.
    let mut moved_terminal_focus: Option<Option<bool>> = None;
    // The tab the move that reached this attachment asked to show.
    let mut moved_tab_id: Option<TabId> = None;
    let started_session_ends = session_move::StartedSessionEnds::default();

    let (ending, session_id) = loop {
        let shared_sessions_base_directory = resolve_shared_sessions_base_directory_for_layer(
            viewer_config_reading.find_startup_app_config_layer(),
        );
        let client_config = koshi_link::config::resolve_client_config(
            viewer_config_reading
                .find_startup_app_config_layer()
                .cloned(),
        );
        for warning in &viewer_config_reading.config_warnings {
            tracing::warn!("{warning}");
        }
        let JoinedSession {
            reader: (),
            writer,
            connection_token,
            attach_answer:
                SessionAttachAnswer {
                    client_id: _,
                    session_id,
                    resume_token,
                    notification_queue,
                    held_panes,
                    client_origin,
                    session_os_family,
                    last_taken_request_id,
                    session_uptime,
                },
            attach_answered_at,
            transfer_ticket,
            attach_viewer_consent,
            local_address: _,
            server_access,
        } = arrived_session.joined_session.release_joined_session();
        let session_mover = session_move::SessionMover::from_input_relay(
            input_relay.clone(),
            started_session_ends.clone(),
        );
        let incoming_sender = arrived_session.incoming_sender;
        let incoming_receiver = arrived_session.incoming_receiver;
        let link_check = arrived_session.link_check;

        // The viewer half: this terminal's own keymap, colors and hint bar, read
        // from this user's config files. Its frames arrive over the connection,
        // and the delivery receiver it holds has no sender. It holds the cleanup
        // guard that restores this outer terminal.
        let config_file_watch = match config_directory {
            Some(config_directory) => match viewer_config_watch::start_viewer_config_watch(
                config_directory,
                viewer_config_reading.clone(),
                incoming_sender.clone(),
            ) {
                Ok(config_file_watch) => Some(config_file_watch),
                Err(watch_start_failure_text) => {
                    tracing::warn!("{watch_start_failure_text}");
                    viewer_config_reading
                        .config_warnings
                        .push(watch_start_failure_text);
                    None
                }
            },
            None => None,
        };
        let mut client = terminal::build_client_with_config_reading(
            client_id,
            get_terminal_viewport_size(),
            // This terminal's own guard restores it once, after the last
            // attachment.
            TerminalCleanupGuard::default(),
            viewer_config_reading.clone(),
            Arc::clone(&input_read_clock),
        );
        client.set_session_id(session_id);
        client.set_session_local(matches!(&home, Home::Local { .. }));
        client.set_viewer_screen_requestable(
            matches!(&home, Home::Local { .. }) && client_origin.has_session_account_access(),
        );
        client.set_output_terminal(terminal_owner.is_output_terminal());
        client.set_border_glyph_set(console_glyphs::detect_border_glyph_set());
        client.set_color_depth(console_colors::detect_color_depth());
        for notice in move_notices.drain(..) {
            client.post_core_notification(
                NotificationSeverity::Warning,
                &notice,
                NonZeroU32::MIN,
                SystemTime::now(),
            );
        }
        apply_session_notification_queue(
            &mut client,
            session_id,
            &notification_queue,
            &held_panes,
            &|_| false,
        );
        let list_shared_sessions_base_directory = shared_sessions_base_directory.clone();
        let upload_destination =
            find_upload_destination(&home, session_id, shared_sessions_base_directory);
        let remote_session = match &upload_destination {
            Some(UploadDestination::Remote(remote_session)) => Some(remote_session.clone()),
            Some(UploadDestination::OtherAccount { .. }) | None => None,
        };
        let mut uplink = Uplink {
            uplink_writer: Some(spawn_uplink_writer(writer)),
            registry: ActionRegistry::new(),
            next_request_id: FIRST_POST_ATTACH_REQUEST_ID
                .max(last_taken_request_id.map_or(0, |last_taken| last_taken + 1)),
            untaken_inputs: VecDeque::new(),
            offline_hold: None,
            held_input_typed_at: None,
            lost_input: LostInput::default(),
            answered_input_refusal_count: 0,
            session_clock: SessionClock::default(),
            session_answered_at: None,
            link_check,
            line_check: LineCheck::default(),
            sent_placement_preview_target: None,
            is_sent_viewer_local_input_mode_on: false,
            sent_viewer_consent: attach_viewer_consent,
            sent_is_terminal_focused: None,
            session_name: session_id.to_string(),
            server_label: None,
            access_end_watch: AccessEndWatch::default(),
            is_linked: true,
            link_serial: 0,
            transfer_ticket,
            remote_link_timeout_ms: client_config.remote_link_timeout_ms,
            paste_upload: PasteUpload::from_destination(
                upload_destination,
                incoming_sender.clone(),
            ),
            pane_download: PaneDownload::from_remote_session(
                remote_session,
                incoming_sender.clone(),
            ),
            forward_job_sender: None,
            forwarded_port_reader: None,
            transfer_ticket_slot: Arc::new(std::sync::Mutex::new(None)),
            incoming_sender: incoming_sender.clone(),
            is_automatic_forwarding_on: false,
            local_echo: LocalEcho::new(
                matches!(&home, Home::Remote { .. }),
                client.get_client_config().local_echo,
            ),
            can_find_pane_links: client_origin.has_whole_machine_grant(),
            session_os_family,
            waiting_link_click: None,
            session_folder_follow: session_folder_follow::start_session_folder_follow(
                &home,
                client_origin,
                &incoming_sender,
            ),
            session_mover,
            session_list_link: session_list_link::SessionListLink::default(),
            shared_sessions_base_directory: list_shared_sessions_base_directory,
            replayed_events: arrived_session.first_events,
            image_cache: arrived_session.image_cache,
        };
        uplink.take_attach_uptime(&mut client, session_uptime, attach_answered_at);
        uplink.take_server_access(&mut client, server_access);
        uplink.set_transfer_ticket(uplink.transfer_ticket.clone());
        if let Some(tab_id) = moved_tab_id.take() {
            session_list_link::focus_tab(&mut client, &mut uplink, tab_id);
        }
        // A session this terminal moved to joined at the size of the moment the
        // move started, and heard of no focus change.
        if let Some(is_terminal_focused) = moved_terminal_focus {
            report_terminal_size_with_cell_size(
                &mut client,
                &mut uplink,
                &mut cell_size_query,
                terminal::read_local_cell_size(),
            );
            if let Some(is_terminal_focused) = is_terminal_focused {
                uplink.send_terminal_focus(is_terminal_focused);
            }
        }
        let saved_server = find_home_saved_server(&home);
        uplink.send_viewer_consent(build_home_viewer_consent(
            &home,
            saved_server.as_ref(),
            client.get_client_config(),
        ));
        remote_action_question::ask_remote_action_question(
            &mut client,
            saved_server.as_ref(),
            client_origin,
            should_read_input,
            config_directory.is_some(),
        );
        let shown_attach_settings = AttachSettings {
            graphics_support,
            max_frames_per_second: client.get_client_config().max_frames_per_second,
        };
        let ending = run_attachment(
            &home,
            session_id,
            client_id,
            connection_token,
            resume_token,
            &mut client,
            &mut screen,
            &mut uplink,
            shown_attach_settings,
            &mut cell_size_query,
            &mut terminal_writer,
            incoming_sender,
            incoming_receiver,
            config_directory,
        );
        drop(uplink);
        drop(client);
        drop(config_file_watch);
        let moved_session = match ending {
            AttachmentEnding::SwitchSession(moved_session) => *moved_session,
            ending => break (ending, session_id),
        };
        let session_move::MovedSession {
            home: next_home,
            session_id: next_session_id,
            arrived_session: next_arrived_session,
            tab_id: next_tab_id,
            viewer_config_reading: next_viewer_config_reading,
            notices,
            is_terminal_focused,
            unshown_started_session,
        } = moved_session;
        if let Some(unshown_started_session) = unshown_started_session {
            unshown_started_session.mark_shown();
        }
        moved_terminal_focus = Some(is_terminal_focused);
        moved_tab_id = next_tab_id;
        home = next_home;
        arrived_session = next_arrived_session;
        viewer_config_reading = next_viewer_config_reading;
        move_notices = notices;
        client_id = arrived_session.joined_session.get_client_id();
        initialize_session_log(
            viewer_config_reading.find_startup_app_config_layer(),
            next_session_id,
        );
        *image_output_ready_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            arrived_session.incoming_sender.clone();
        screen.forget_session();
    };

    // The terminal is restored before the ending message is printed, and the
    // message lands on the shell's own screen. The screen holds no unwritten
    // byte: each frame ends with a flush of its output. Shutting the terminal
    // owner down writes the mode cleanup, which leaves the alternate screen
    // and shows the cursor. Dropping the guard then runs its cleanup hooks.
    // The watch stops after that. Then every move thread and every end of a
    // session that a move started and this terminal never showed is waited
    // for, and each end that failed prints one line. A termination signal the
    // watch took ends the process after that wait, before the ending message.
    drop(screen);
    terminal_owner.shutdown_terminal();
    drop(terminal_cleanup_guard);
    drop(terminal_close_watch);
    if started_session_ends.has_running_thread() {
        let _ = writeln!(
            io::stderr(),
            "Stopping a session move, and ending any session it started."
        );
    }
    for end_failure in started_session_ends.wait_for_session_ends() {
        let _ = writeln!(io::stderr(), "{end_failure}");
    }
    end_process_after_termination_signal();
    report_attachment_ending(&home, ending, session_id, client_executable_watch)
}

/// Where a paste upload of an attachment of `home` to the session
/// `session_id` goes:
///
/// - a session on a server: that server, through transfer connections that
///   present the ticket the server handed the attach
///   ([`Uplink::transfer_ticket`]);
/// - a session that another account of this machine runs, which a folder of
///   `shared_sessions_base_directory` advertises: its socket;
/// - `None` for a session of this account, whose programs read this
///   machine's files.
fn find_upload_destination(
    home: &Home,
    session_id: SessionId,
    shared_sessions_base_directory: Option<PathBuf>,
) -> Option<UploadDestination> {
    match home {
        Home::Remote {
            saved_server_handle,
        } => Some(UploadDestination::Remote(RemoteSession {
            saved_server_handle: saved_server_handle.clone(),
            session_id,
        })),
        Home::Local {
            runtime_directory,
            owner_user_id: Some(owner_user_id),
        } if is_other_account(*owner_user_id) => Some(UploadDestination::OtherAccount {
            runtime_directory: runtime_directory.clone(),
            shared_sessions_base_directory,
            session_id,
            owner_user_id: *owner_user_id,
        }),
        Home::Local { .. } => None,
    }
}

/// Whether `owner_user_id` names an account other than the one this process
/// runs as. Always `false` on Windows, where no user id names a session.
fn is_other_account(owner_user_id: u32) -> bool {
    #[cfg(unix)]
    {
        owner_user_id != koshi_paths::get_effective_user_id()
    }
    #[cfg(windows)]
    {
        let _ = owner_user_id;
        false
    }
}

/// Run one attachment: paint every frame the session sends, send this
/// terminal's keys, mouse and resizes back, and report how the stream ended.
///
/// One loop serves both homes. Everything transport-shaped is already settled
/// by the time it starts: the connection arrives as the two halves behind
/// `uplink` and `incoming_receiver`, and a session replacing its own process image
/// comes back through [`reconnect_after_restart`], which re-enters `home` the way that home
/// is entered.
///
/// A link the loop leaves to get another one gets `Leaving` as its last
/// request, and its writer thread ends once it has written it. Then
/// [`run_without_link`] runs: a session replacing its own process image comes
/// back through [`reconnect_after_restart`], and a remote viewer whose link
/// breaks dials its server again through [`dial_remote`] while
/// `remote-reconnect` is on. Every event left in the batch that ended the link
/// goes to [`run_without_link`] first, in order. A link it gets back is
/// installed, the terminal's size is reported on it, and the input a restart
/// held is sent after that. A local viewer whose link breaks ends the loop.
///
/// The quit keybinding ends the loop at once. With a link, `core:quit` goes up
/// first, and the loop waits up to [`MAX_QUIT_WRITE_WAIT_DURATION`] for the
/// writer thread to hand it to the socket, then ends as
/// [`AttachmentEnding::Detached`] without waiting for the session's `Detached`
/// frame. With no link, the loop ends as
/// [`AttachmentEnding::LeftWhileReconnecting`].
///
/// Each input event is judged at the instant the input thread read it. Every
/// input timer due at that instant runs before the event: an open sequence's
/// ambiguity deadline and hint deadline, a placement tab hover, and a
/// selection drag's edge scroll ([`expire_input_timers`]). At the end of a
/// pass the timers run at the clock, and they do not run while an event the
/// input thread read has not reached the loop. Example: the input thread reads
/// `a` 400 ms into `<C-y>`'s 500 ms deadline, and the loop draws a frame until
/// 600 ms: `a` continues the sequence.
///
/// On `Home::Remote`, the loop sends `Ping` in its first pass, after the first
/// group of events already queued, at most
/// [`MAX_INCOMING_EVENT_COUNT_PER_PASS`], then once every heartbeat interval of
/// `remote-link-timeout-ms` ([`compute_heartbeat_interval`]) after the last
/// one, on the link it holds then. Each link the loop gets back carries one
/// right after its size report. [`LocalEcho::build_heartbeat_request`] says
/// when that `Ping` is a `MeasureRoundTrip`. Example: `30000` sends one at the
/// start, then one every 10 seconds.
///
/// On `Home::Remote`, the loop also runs the answer check of its link
/// ([`link_check::LinkCheck`]). A link that the check finds dead after a change
/// of the network counts as dropped, and its forwards, uploads and downloads
/// leave it too ([`Uplink::end_silent_connections`]).
///
/// A `SwitchTo` of the session starts a move
/// ([`session_move::SessionMover::start_move`]): the loop goes on with this
/// session, and ends as [`AttachmentEnding::SwitchSession`] once the target
/// showed its first frame and the input was handed to it. A session of this
/// machine that ends while a move runs ends the loop only if the move fails.
///
/// A loop that ends as [`AttachmentEnding::SwitchSession`] ends the drag on
/// this session first, and names on [`session_move::MovedSession::notices`] an
/// upload, a download and a question that it leaves.
///
/// A loop that ends as [`AttachmentEnding::TerminalGone`],
/// [`AttachmentEnding::SwitchSession`] or
/// [`AttachmentEnding::RemoteRefusedThisBuild`] ends every forward first
/// ([`Uplink::end_all_forwards`]), waiting at most
/// [`MAX_QUIT_WRITE_WAIT_DURATION`].
///
/// A loop that ends as [`AttachmentEnding::TerminalGone`] or
/// [`AttachmentEnding::SwitchSession`] queues `Leaving` with `is_returning`
/// set to `false` as its last request, then waits up to
/// [`MAX_QUIT_WRITE_WAIT_DURATION`] for the writer thread to hand it to the
/// socket.
///
/// `connection_token` is the token the open connection was opened under, which
/// [`reconnect_after_restart`] reads and stamps with the token of the connection this client
/// comes back on.
///
/// `client_id` is the client the open connection joined as. A redial or a
/// return after a restart that a session answers with a fresh client replaces
/// it, and the viewer's own id with it.
///
/// `resume_token` is the secret the open connection's attach minted, presented
/// on the next redial to get that attach's view back, and on the return after
/// a restart to prove the claim on `client_id`. Every reconnection stamps it
/// with the secret its own attach minted.
///
/// `terminal_writer` takes the bytes this client writes to its terminal
/// outside a painted frame: each Shift mouse reporting change, each host
/// write, and each clipboard copy that goes out as `OSC 52`
/// (`clipboard_copy`).
///
/// A clipboard copy is the bytes of every `ClipboardCopyPart` read on the
/// current connection since its last `ClipboardCopyRequested`, then that
/// event's bytes ([`clipboard_copy::HeldCopyParts`]). A copy longer than
/// [`clipboard_copy::MAX_HELD_COPY_BYTE_COUNT`] reaches no clipboard. A new connection drops
/// the parts held from the connection before it. Example: the parts `ab` and
/// `cd`, then `ClipboardCopyRequested` `ef`, copy `abcdef` once. A loop that ends waits for the write of this
/// machine's clipboard that runs and for the one that waits, at most 5 seconds
/// each.
///
/// `config_directory` is the folder of this user's `koshi.kdl`, where an
/// `Always` answer to an open request's question adds its URL scheme
/// (`viewer_open_request`), and where the answer to the question whether the
/// server may act on this machine goes (`remote_action_question`). A loop
/// that ends waits until that answer is written.
#[allow(clippy::too_many_arguments)]
fn run_attachment<B: Backend, W: Write>(
    home: &Home,
    session_id: SessionId,
    client_id: ClientId,
    connection_token: ConnectionToken,
    resume_token: Option<ConnectionToken>,
    client: &mut Client,
    screen: &mut Screen<B>,
    uplink: &mut Uplink,
    attach_settings: AttachSettings,
    cell_size_query: &mut terminal::CellSizeQuery,
    terminal_writer: &mut W,
    incoming_sender: mpsc::SyncSender<Incoming>,
    incoming_receiver: mpsc::Receiver<Incoming>,
    config_directory: Option<&Path>,
) -> AttachmentEnding {
    run_attachment_with_host_tools(
        home,
        session_id,
        client_id,
        connection_token,
        resume_token,
        client,
        screen,
        uplink,
        attach_settings,
        cell_size_query,
        terminal_writer,
        incoming_sender,
        incoming_receiver,
        config_directory,
        crate::viewer_opener::open_on_viewer,
        clipboard_copy::find_host_clipboard_writer(),
        clipboard_read_request::read_host_clipboard,
    )
}

/// [`run_attachment`] with the programs of this machine it uses:
/// `open_viewer_targets` opens the targets of an open request,
/// `host_clipboard_writer` writes the clipboard, or is `None` where every copy
/// goes out as `OSC 52`, and `host_clipboard_reader` reads the clipboard.
#[allow(clippy::too_many_arguments)]
fn run_attachment_with_host_tools<B: Backend, W: Write>(
    home: &Home,
    session_id: SessionId,
    mut client_id: ClientId,
    mut connection_token: ConnectionToken,
    mut resume_token: Option<ConnectionToken>,
    client: &mut Client,
    screen: &mut Screen<B>,
    uplink: &mut Uplink,
    attach_settings: AttachSettings,
    cell_size_query: &mut terminal::CellSizeQuery,
    terminal_writer: &mut W,
    incoming_sender: mpsc::SyncSender<Incoming>,
    incoming_receiver: mpsc::Receiver<Incoming>,
    config_directory: Option<&Path>,
    open_viewer_targets: viewer_open_request::ViewerOpenTargetOpener,
    host_clipboard_writer: Option<clipboard_copy::HostClipboardWriter>,
    host_clipboard_reader: clipboard_read_request::HostClipboardReader,
) -> AttachmentEnding {
    // Which connection the loop is reading. Coming back after the session
    // replaces its own process image counts up, and the loop drops every frame
    // that does not carry this number.
    let mut current_connection_index: u64 = INITIAL_CONNECTION_INDEX;
    let mut viewer_open_requests = viewer_open_request::ViewerOpenRequests::new(
        open_viewer_targets,
        incoming_sender.clone(),
        config_directory.map(Path::to_path_buf),
    );
    let local_runtime_directory = ipc_client::resolve_runtime_directory().ok();
    let mut viewer_socket_requests = viewer_socket_request::ViewerSocketRequests::new(
        config_directory.map(Path::to_path_buf),
        local_runtime_directory,
        incoming_sender.clone(),
    );
    let mut clipboard_read_requests = clipboard_read_request::ClipboardReadRequests::new(
        incoming_sender.clone(),
        host_clipboard_reader,
    );
    let mut forward_start_requests = forward_start_request::ForwardStartRequests::new(
        config_directory.map(Path::to_path_buf),
        incoming_sender.clone(),
    );
    let mut clipboard_copies =
        clipboard_copy::ClipboardCopies::new(incoming_sender.clone(), host_clipboard_writer);
    let mut remote_action_save_thread: Option<thread::JoinHandle<()>> = None;
    let mut last_mouse_frame: Option<MouseFrame> = None;
    let mut deferred_incoming_event = None;
    // What the viewer has decided and not yet written. The pass that decided it
    // ends by writing all of it, so this holds one pass's worth: the events that
    // arrived together. It is bounded by [`MAX_PENDING_MOUSE_ACTION_COUNT`], which every path
    // that adds to it goes through [`queue_mouse_actions`] to keep.
    let mut pending_mouse_actions: Vec<MouseAction> = Vec::new();
    // The border moves written and not yet answered, newest last. A move names
    // the whole distance from the drag anchor and the anchor advances only on an
    // answer, so these are the cells the next move for the same border must not
    // ask for a second time.
    let mut sent_border_moves: Vec<SentBorderMove> = Vec::new();
    // The parts of the copy that the next `ClipboardCopyRequested` ends. A
    // new connection starts with none.
    let mut held_copy_parts = clipboard_copy::HeldCopyParts::default();
    // A remote home sends a `Ping` at once, then every third of the link
    // timeout on whichever link the loop holds; a local home sends none.
    let remote_link_timeout_ms = uplink.remote_link_timeout_ms;
    let ping_interval = compute_heartbeat_interval(remote_link_timeout_ms);
    // A placement preview animation and every slide step once per frame
    // interval.
    let frame_interval = compute_frame_interval(client.get_client_config().max_frames_per_second);
    let mut next_ping_at = match home {
        Home::Remote { .. } => Some(Instant::now()),
        Home::Local { .. } => None,
    };
    // Reports a change of this machine's addresses, for a link that crosses a
    // network.
    let network_watch = match home {
        Home::Remote { .. } => Some(NetworkWatch::start(incoming_sender.clone())),
        Home::Local { .. } => None,
    };

    let attachment_ending = loop {
        write_host_reply_bytes(uplink, terminal_writer);
        let current_time = Instant::now();
        let next_wakeup_duration = select_earliest_duration(
            select_earliest_duration(
                select_earliest_duration(
                    select_earliest_duration(
                        client.compute_next_key_wakeup(current_time),
                        select_earliest_duration(
                            client.compute_next_mouse_wakeup(current_time),
                            uplink.compute_next_link_click_wakeup(current_time),
                        ),
                    ),
                    select_earliest_duration(
                        select_earliest_duration(
                            uplink.paste_upload.compute_next_wakeup(current_time),
                            uplink.access_end_watch.compute_next_wakeup(),
                        ),
                        uplink.pane_download.compute_next_wakeup(current_time),
                    ),
                ),
                select_earliest_duration(
                    select_earliest_duration(
                        select_earliest_duration(
                            viewer_socket_requests.compute_next_wakeup(current_time),
                            forward_start_requests.compute_next_wakeup(current_time),
                        ),
                        clipboard_read_requests.compute_next_wakeup(current_time),
                    ),
                    next_ping_at
                        .map(|ping_due_at| ping_due_at.saturating_duration_since(current_time)),
                ),
            ),
            select_earliest_duration(
                select_earliest_duration(
                    select_earliest_duration(
                        client.compute_next_placement_tab_hover_wakeup(current_time),
                        client.compute_next_notification_wakeup(current_time),
                    ),
                    select_earliest_duration(
                        select_earliest_duration(
                            client.compute_next_reconnected_tag_wakeup(current_time),
                            uplink.local_echo.compute_next_wakeup(current_time),
                        ),
                        uplink
                            .link_check
                            .as_ref()
                            .and_then(|link_check| link_check.compute_next_wakeup(current_time)),
                    ),
                ),
                select_earliest_duration(
                    screen.compute_next_image_wakeup_at(current_time),
                    screen.compute_next_placement_animation_wakeup_at(current_time, frame_interval),
                ),
            ),
        );
        let sleep_clock = MachineSleepClock::start(next_wakeup_duration);
        let incoming_event = match deferred_incoming_event
            .take()
            .or_else(|| uplink.replayed_events.pop_front())
        {
            Some(incoming_event) => Some(incoming_event),
            None => match next_wakeup_duration {
                Some(wakeup_duration) => match incoming_receiver.recv_timeout(wakeup_duration) {
                    Ok(incoming_event) => Some(incoming_event),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break AttachmentEnding::ConnectionDied;
                    }
                },
                None => match incoming_receiver.recv() {
                    Ok(incoming_event) => Some(incoming_event),
                    Err(_) => break AttachmentEnding::ConnectionDied,
                },
            },
        };
        let sleep_duration = sleep_clock.find_sleep_duration();
        if let Some(sleep_duration) = sleep_duration {
            uplink.note_machine_sleep(client, sleep_duration);
        }
        let mut has_network_changed = network_watch.as_ref().is_some_and(|network_watch| {
            network_watch.take_network_change() || sleep_duration.is_some()
        });
        // Take a bounded group of queued events. A full group leaves the next
        // event in the channel, so the next pass starts without waiting and
        // image output, input timers, and outbound requests run between groups.
        // The events a move read before this attachment go first, with nothing
        // of the channel among them.
        let (incoming_batch_events, deferred_event) = if uplink.replayed_events.is_empty() {
            build_incoming_batch(incoming_event, &incoming_receiver)
        } else {
            let replayed_batch = incoming_event
                .into_iter()
                .chain(uplink.replayed_events.drain(..))
                .collect();
            (replayed_batch, None)
        };
        deferred_incoming_event = deferred_event;

        let mut incoming_batch_events = incoming_batch_events.into_iter().peekable();
        let mut attachment_ending = None;
        // The last painted update this pass applied.
        let mut applied_update_sequence = None;
        while let Some(incoming_event) = incoming_batch_events.next() {
            match incoming_event {
                // A frame read from a connection this client has already left:
                // the reader of the connection before a restart ends by
                // reporting that socket closing.
                Incoming::Frame {
                    connection_index, ..
                }
                | Incoming::Painted {
                    connection_index, ..
                }
                | Incoming::ImageChunk {
                    connection_index, ..
                }
                | Incoming::ViewerSocketFrame {
                    connection_index, ..
                }
                | Incoming::ViewerSocketLocalBytes {
                    connection_index, ..
                }
                | Incoming::ViewerSocketLocalEnded {
                    connection_index, ..
                }
                | Incoming::ViewerSocketLocalWriterFinished {
                    connection_index, ..
                }
                | Incoming::ViewerSocketLocalConnectFinished {
                    connection_index, ..
                } if connection_index != current_connection_index => {}
                Incoming::Painted {
                    received_painted_frame,
                    ..
                } => {
                    let update_sequence = received_painted_frame.update_sequence;
                    let frame_client = &received_painted_frame.painted_frame.client_snapshot;
                    if uplink.take_input_report(
                        client,
                        frame_client.last_taken_request_id,
                        frame_client.input_refusal_count,
                    ) {
                        client.end_mouse_gestures();
                        sent_border_moves.clear();
                        pending_mouse_actions.clear();
                    }
                    uplink
                        .local_echo
                        .take_frame_numbers(&received_painted_frame);
                    let adopted_render_snapshot = match uplink
                        .image_cache
                        .adopt_painted_frame(received_painted_frame)
                    {
                        Ok(adopted_render_snapshot) => adopted_render_snapshot,
                        Err(painted_frame_error) => {
                            tracing::warn!(
                                %painted_frame_error,
                                "could not accept a painted frame"
                            );
                            attachment_ending = Some(AttachmentEnding::ConnectionDied);
                            break;
                        }
                    };
                    applied_update_sequence = Some(update_sequence);
                    // An update that the next event of the group replaces with
                    // a newer update is applied and not drawn.
                    let is_replaced_by_next_update = matches!(
                        incoming_batch_events.peek(),
                        Some(Incoming::Painted { connection_index, .. })
                            if *connection_index == current_connection_index
                    );
                    if let Some(render_snapshot) = adopted_render_snapshot {
                        uplink.local_echo.take_render_snapshot(&render_snapshot);
                        if !is_replaced_by_next_update {
                            screen.predicted_echo =
                                uplink.local_echo.build_predicted_echo(Instant::now());
                            draw_completed_painted_frame(
                                screen,
                                client,
                                cell_size_query,
                                &mut last_mouse_frame,
                                render_snapshot,
                            );
                        }
                    }
                }
                Incoming::ImageChunk {
                    image_chunk_frame, ..
                } => match uplink.image_cache.accept_image_chunk(&image_chunk_frame) {
                    Ok(Some(render_snapshot)) => {
                        uplink.local_echo.take_render_snapshot(&render_snapshot);
                        screen.predicted_echo =
                            uplink.local_echo.build_predicted_echo(Instant::now());
                        draw_completed_painted_frame(
                            screen,
                            client,
                            cell_size_query,
                            &mut last_mouse_frame,
                            render_snapshot,
                        );
                    }
                    Ok(None) => {}
                    Err(chunk_error) => {
                        tracing::warn!(%chunk_error, "could not accept an image chunk");
                        attachment_ending = Some(AttachmentEnding::ConnectionDied);
                        break;
                    }
                },
                Incoming::ViewerSocketFrame {
                    connection_index,
                    viewer_socket_frame,
                } => {
                    viewer_socket_requests.handle_session_socket_frame(
                        uplink,
                        client,
                        connection_index,
                        viewer_socket_frame,
                    );
                }
                Incoming::ClipboardReadFinished {
                    connection_index,
                    clipboard_read_request_id,
                    outcome,
                } => {
                    clipboard_read_requests.handle_clipboard_read_finished(
                        uplink,
                        client,
                        connection_index,
                        clipboard_read_request_id,
                        outcome,
                        Instant::now(),
                    );
                }
                Incoming::HostClipboardWriteEnded => {
                    clipboard_copies.settle_host_write(terminal_writer);
                    if !clipboard_copies.is_writing() {
                        clipboard_read_requests.start_waiting_read(uplink);
                    }
                }
                Incoming::ViewerSocketLocalBytes {
                    connection_index,
                    viewer_socket_request_id,
                    bytes,
                    byte_permit,
                } => {
                    viewer_socket_requests.handle_local_socket_bytes(
                        uplink,
                        connection_index,
                        viewer_socket_request_id,
                        bytes,
                        byte_permit,
                    );
                }
                Incoming::ViewerSocketLocalEnded {
                    connection_index,
                    viewer_socket_request_id,
                } => {
                    viewer_socket_requests.handle_local_socket_ended(
                        uplink,
                        connection_index,
                        viewer_socket_request_id,
                    );
                }
                Incoming::ViewerSocketLocalWriterFinished {
                    connection_index,
                    viewer_socket_request_id,
                } => {
                    viewer_socket_requests.handle_local_socket_writer_finished(
                        uplink,
                        connection_index,
                        viewer_socket_request_id,
                    );
                }
                Incoming::ViewerSocketLocalConnectFinished {
                    connection_index,
                    viewer_socket_request_id,
                    local_connection_result,
                } => {
                    viewer_socket_requests.handle_local_socket_connect_finished(
                        uplink,
                        connection_index,
                        viewer_socket_request_id,
                        local_connection_result,
                    );
                }
                Incoming::RemoteServerListSaveFinished {
                    list_key,
                    save_failure_detail,
                } => {
                    remote_server_list_save::post_remote_server_list_save_failure(
                        client,
                        list_key,
                        save_failure_detail.as_deref(),
                    );
                }
                Incoming::RemoteActionSaveFailed {
                    remote_action_save_failure_detail,
                } => {
                    remote_action_question::post_remote_action_save_failure(
                        client,
                        &remote_action_save_failure_detail,
                    );
                }
                Incoming::Frame {
                    session_event_result,
                    ..
                } => {
                    if let Some(frame_ending) = classify_session_event(&session_event_result) {
                        // A session of this machine that ends while a move
                        // runs ends the attachment only if the move fails.
                        let can_move_outlive_ending = matches!(
                            (home, &frame_ending),
                            (_, AttachmentEnding::SessionEnded)
                                | (Home::Local { .. }, AttachmentEnding::ConnectionDied)
                        );
                        attachment_ending = if can_move_outlive_ending {
                            uplink.session_mover.hold_ending(frame_ending)
                        } else {
                            Some(frame_ending)
                        };
                        if attachment_ending.is_some() {
                            break;
                        }
                        continue;
                    }
                    match session_event_result {
                        Ok(SessionEvent::SwitchTo { target, pane_id }) => match target {
                            SwitchTarget::Session {
                                session_id: target_session_id,
                                owner_user_id,
                                session_name,
                            } => {
                                let mut target_home = home.clone();
                                if let Home::Local {
                                    owner_user_id: home_owner_user_id,
                                    ..
                                } = &mut target_home
                                {
                                    *home_owner_user_id = owner_user_id;
                                }
                                let is_shown_session = target_session_id == session_id
                                    && !matches!(
                                        (home, &target_home),
                                        (
                                            Home::Local { owner_user_id: shown_owner_user_id, .. },
                                            Home::Local { owner_user_id: target_owner_user_id, .. },
                                        ) if shown_owner_user_id != target_owner_user_id
                                    );
                                if is_shown_session {
                                    attachment_ending = uplink.session_mover.stay(client);
                                    if attachment_ending.is_some() {
                                        break;
                                    }
                                    continue;
                                }
                                let target_label = match session_name {
                                    Some(session_name) => {
                                        format!("session {}", sanitize_reported_text(&session_name))
                                    }
                                    None => target_session_id.to_string(),
                                };
                                attachment_ending = uplink.session_mover.start_move(
                                    client,
                                    session_move::MoveRequest {
                                        home: target_home,
                                        target: session_move::MoveTarget::Session(Some(
                                            SessionSelector::SessionId(target_session_id),
                                        )),
                                        tab_id: None,
                                        target_label,
                                        attach_settings,
                                        cell_size: cell_size_query.get_current_cell_size(),
                                        config_directory: config_directory.map(Path::to_path_buf),
                                    },
                                    incoming_sender.clone(),
                                );
                                if attachment_ending.is_some() {
                                    break;
                                }
                            }
                            SwitchTarget::SavedServer {
                                server_reference,
                                session_argument,
                            } => uplink.session_mover.ask_to_move(
                                client,
                                &server_reference,
                                session_argument.as_deref(),
                                pane_id,
                                &uplink.session_name,
                            ),
                        },
                        Ok(SessionEvent::ImageCacheReset) => {
                            uplink.image_cache.clear_image_cache();
                            screen.reset_connection();
                        }
                        Ok(SessionEvent::ImageContentReleased { image_content_ids }) => {
                            if let Err(release_error) = uplink
                                .image_cache
                                .release_image_contents(&image_content_ids)
                            {
                                tracing::warn!(%release_error, "could not release image records");
                                attachment_ending = Some(AttachmentEnding::ConnectionDied);
                                break;
                            }
                            screen.release_image_contents(&image_content_ids);
                        }
                        Ok(SessionEvent::ImageContentStart { image_transfer }) => {
                            if let Err(transfer_error) =
                                uplink.image_cache.start_image_transfer(image_transfer)
                            {
                                tracing::warn!(%transfer_error, "could not start an image transfer");
                                attachment_ending = Some(AttachmentEnding::ConnectionDied);
                                break;
                            }
                        }
                        // A rejection ends the placement or move that waits
                        // for it, and posts one `Warning` in this viewer alone.
                        Ok(SessionEvent::CommandRejected {
                            command_id,
                            fired_action,
                            reject_reason,
                            help,
                        }) => {
                            client.reject_sent_command(command_id);
                            client.post_command_rejection(
                                fired_action.as_ref(),
                                reject_reason,
                                help.as_deref(),
                                NonZeroU32::MIN,
                                SystemTime::now(),
                            );
                        }
                        Ok(SessionEvent::NotificationPosted {
                            revision,
                            posted_entry,
                        }) => {
                            if let Err(take_error) = client.take_session_notification_post(
                                revision,
                                posted_entry,
                                &|pane_id| screen.is_pane_content_drawn(pane_id),
                            ) {
                                tracing::warn!(%take_error, "a notification from the session was not taken");
                            }
                        }
                        Ok(SessionEvent::MouseAnswer {
                            request_id,
                            mouse_answers,
                        }) => {
                            if let Some(mouse_frame) = last_mouse_frame.as_ref() {
                                apply_mouse_answers(
                                    client,
                                    mouse_frame,
                                    &mut sent_border_moves,
                                    request_id,
                                    mouse_answers,
                                    &mut pending_mouse_actions,
                                );
                            }
                        }
                        // The stream dropped events, and the answers to the
                        // border moves now on the wire may be among them. A
                        // resync forgets every remembered move, and the next
                        // move asks for its whole distance from the drag
                        // anchor. Nothing is released by this: no round ever
                        // waited. The command rejections the session held
                        // post their `Warning`s after the session's queue is
                        // taken.
                        Ok(SessionEvent::Resync {
                            notification_queue,
                            held_panes,
                            held_command_rejections,
                            dropped_command_rejection_count,
                            download_offers,
                            pane_listening_ports,
                            waiting_viewer_requests,
                            ..
                        }) => {
                            uplink.reconcile_download_offers(client, &download_offers);
                            if let Some(received_pane_listening_ports) = pane_listening_ports {
                                uplink.note_pane_listening_ports_received(
                                    home,
                                    received_pane_listening_ports,
                                );
                            }
                            sent_border_moves.clear();
                            uplink.waiting_link_click = None;
                            client.prepare_placement_reconciliation();
                            client.forget_sent_floating_pane_move();
                            apply_session_notification_queue(
                                client,
                                session_id,
                                &notification_queue,
                                &held_panes,
                                &|pane_id| screen.is_pane_content_drawn(pane_id),
                            );
                            viewer_socket_requests.reset_viewer_sockets(uplink, client);
                            viewer_open_requests
                                .withdraw_unlisted_open_requests(client, &waiting_viewer_requests);
                            clipboard_read_requests.withdraw_unlisted_clipboard_reads(
                                client,
                                &waiting_viewer_requests,
                            );
                            forward_start_requests
                                .withdraw_unlisted_forward_starts(client, &waiting_viewer_requests);
                            if let Err(take_error) = client.take_held_command_rejections(
                                &held_command_rejections,
                                dropped_command_rejection_count,
                                SystemTime::now(),
                            ) {
                                tracing::warn!(%take_error, "the session's held command rejections were not taken");
                            }
                        }
                        // A relayed program notification goes to the terminal
                        // verbatim while this terminal shows them
                        // (`can_show_relayed_notification`). A withdrawal always
                        // goes. Bytes of any other shape go nowhere.
                        Ok(SessionEvent::HostWrite { host_write_bytes }) => {
                            let is_written =
                                match host_write_check::find_host_write_kind(&host_write_bytes) {
                                    Some(host_write_check::HostWriteKind::Withdrawal) => true,
                                    Some(host_write_check::HostWriteKind::Notification) => {
                                        can_show_relayed_notification(
                                            home,
                                            &uplink.sent_viewer_consent,
                                        )
                                    }
                                    None => {
                                        tracing::warn!(
                                        byte_count = host_write_bytes.len(),
                                        "a host write that is no relayed notification was dropped"
                                    );
                                        false
                                    }
                                };
                            if is_written {
                                let _ = terminal_writer.write_all(&host_write_bytes);
                                let _ = terminal_writer.flush();
                            }
                        }
                        // The first bytes of a long copy wait for the
                        // `ClipboardCopyRequested` that ends it.
                        Ok(SessionEvent::ClipboardCopyPart { copied_bytes }) => {
                            held_copy_parts.add_copy_part(&copied_bytes);
                        }
                        Ok(SessionEvent::ClipboardCopyRequested {
                            clipboard_targets,
                            copied_bytes,
                            copy_request_id,
                            ..
                        }) => {
                            let is_own_copy = copy_request_id.is_some_and(|copy_request_id| {
                                client.take_sent_copy_request_id(copy_request_id)
                            });
                            let is_copy_allowed = is_own_copy
                                || uplink.sent_viewer_consent.can_server_write_clipboard;
                            match held_copy_parts.take_whole_copy(copied_bytes) {
                                Some(whole_copy_bytes) if is_copy_allowed => {
                                    clipboard_read_requests.record_session_clipboard_copy(
                                        &clipboard_targets,
                                        &whole_copy_bytes,
                                    );
                                    clipboard_copies.take_clipboard_copy(
                                        terminal_writer,
                                        &clipboard_targets,
                                        whole_copy_bytes,
                                    );
                                }
                                Some(_) => {}
                                None => tracing::warn!(
                                    "a clipboard copy longer than {} bytes reached no clipboard",
                                    clipboard_copy::MAX_HELD_COPY_BYTE_COUNT
                                ),
                            }
                        }
                        // `koshi actions run` asked this viewer to run one
                        // viewer-local action; the answer names the request.
                        // The pass ends with the refresh that paints the
                        // result.
                        Ok(SessionEvent::ClientActionRequested {
                            client_action_request_id,
                            action_reference,
                        }) => {
                            let refusal = uplink.run_requested_client_action(
                                client,
                                &action_reference,
                                last_mouse_frame.as_ref(),
                            );
                            uplink.send_request(IpcRequestKind::ClientActionAnswer {
                                client_action_request_id,
                                refusal,
                            });
                        }
                        // A pane asked this terminal to carry one forward
                        // (`forward_start_request`).
                        Ok(SessionEvent::ForwardStartRequested {
                            forward_start_request_id,
                            pane_id,
                            direction,
                            listen_end,
                            connect_end,
                        }) => {
                            forward_start_requests.take_forward_start_request(
                                uplink,
                                client,
                                home,
                                forward_start_request::RequestedForward {
                                    forward_start_request_id,
                                    pane_id,
                                    direction,
                                    listen_end,
                                    connect_end,
                                },
                            );
                        }
                        // The pane command that made the request ended.
                        Ok(SessionEvent::ViewerRequestWithdrawn { viewer_request }) => {
                            match viewer_request {
                                ViewerRequest::OpenOnViewer {
                                    open_on_viewer_request_id,
                                } => viewer_open_requests
                                    .withdraw_open_request(client, open_on_viewer_request_id),
                                ViewerRequest::ClipboardRead {
                                    clipboard_read_request_id,
                                } => clipboard_read_requests
                                    .withdraw_clipboard_read(client, clipboard_read_request_id),
                                ViewerRequest::ForwardStart {
                                    forward_start_request_id,
                                } => forward_start_requests
                                    .withdraw_forward_start(client, forward_start_request_id),
                            }
                        }
                        // The whole set of pane listening ports changed:
                        // the forward worker reconciles the automatic
                        // forwards with it.
                        Ok(SessionEvent::PaneListeningPortsChanged {
                            pane_listening_ports,
                        }) => {
                            uplink.note_pane_listening_ports_received(home, pane_listening_ports);
                        }
                        Ok(SessionEvent::RoundTripAnswer {
                            request_id,
                            session_uptime,
                        }) => {
                            uplink.take_round_trip_uptime(request_id, session_uptime);
                            uplink.local_echo.take_round_trip_answer(
                                request_id,
                                Instant::now(),
                                screen.find_newest_snapshot(),
                            );
                        }
                        // A pane of the session offers this viewer files.
                        Ok(SessionEvent::DownloadOffered {
                            download_id,
                            offer_summary,
                        }) => {
                            uplink.take_download_offer(client, download_id, &offer_summary);
                        }
                        // The `koshi download` that made an offer ended.
                        Ok(SessionEvent::DownloadOfferWithdrawn { download_id }) => {
                            uplink.withdraw_download_offer(client, download_id);
                        }
                        // A pane that stopped waiting takes its toasts
                        // down; its entries stay in the center.
                        Ok(SessionEvent::PaneAttentionCleared { pane_id, .. }) => {
                            client.withdraw_pane_toasts(pane_id);
                        }
                        // A pane that closed takes its toasts down, and its
                        // entries' cards show `pane closed`.
                        Ok(SessionEvent::PaneRemoved { pane_id }) => {
                            client.apply_notification_pane_removal(pane_id);
                        }
                        // A pane asked this terminal to share one of its
                        // environment's sockets (`viewer_socket_request`).
                        Ok(SessionEvent::ViewerSocketRequested {
                            viewer_socket_request_id,
                            pane_id,
                            variable_name,
                        }) => {
                            viewer_socket_requests.take_viewer_socket_request(
                                uplink,
                                client,
                                home,
                                current_connection_index,
                                viewer_socket_request_id,
                                pane_id,
                                variable_name,
                            );
                        }
                        // A pane asked this terminal to open targets
                        // (`viewer_open_request`).
                        Ok(SessionEvent::OpenOnViewerRequested {
                            open_on_viewer_request_id,
                            pane_id,
                            targets,
                            options,
                        }) => {
                            viewer_open_requests.take_open_request(
                                uplink,
                                client,
                                home,
                                current_connection_index,
                                open_on_viewer_request_id,
                                pane_id,
                                targets,
                                options,
                            );
                        }
                        // The session looked a Ctrl+click up. A file opens on
                        // this machine, and the program gets no click. Only a
                        // terminal of another machine looks a click up.
                        Ok(SessionEvent::PaneLinkFound {
                            request_id,
                            pane_link,
                        }) => {
                            if let Home::Remote {
                                saved_server_handle,
                            } = home
                            {
                                let server_reference =
                                    saved_server_handle.refresh_server_reference();
                                match uplink.take_click_answer(
                                    request_id,
                                    pane_link,
                                    &server_reference,
                                ) {
                                    Some(pane_link_click::ClickAnswer::Open(clicked_target)) => {
                                        pending_mouse_actions.clear();
                                        client.forget_left_press();
                                        viewer_open_requests.open_clicked_target(
                                            uplink,
                                            client,
                                            saved_server_handle,
                                            current_connection_index,
                                            clicked_target,
                                        );
                                    }
                                    Some(pane_link_click::ClickAnswer::NothingThere(path_text)) => {
                                        pane_link_click::post_missing_path(
                                            client,
                                            &path_text,
                                            &server_reference,
                                        );
                                    }
                                    None => {}
                                }
                            }
                        }
                        // A pane asked this terminal to read its clipboard.
                        Ok(SessionEvent::ClipboardReadRequested {
                            clipboard_read_request_id,
                            pane_id,
                        }) => {
                            clipboard_read_requests.take_clipboard_read_request(
                                uplink,
                                client,
                                home,
                                current_connection_index,
                                clipboard_read_request_id,
                                pane_id,
                                clipboard_copies.is_writing(),
                            );
                        }
                        // A `PaneAttentionRaised` frame changes nothing in this
                        // client. Every other unhandled frame is a `Pong`, which
                        // carries nothing. The frames that end the attachment
                        // leave the loop above.
                        _ => {}
                    }
                }
                // An input thread runs only for a terminal that had keys to
                // read, so its hangup is this terminal going away while the
                // session runs on.
                Incoming::Input(terminal_input)
                    if matches!(
                        terminal_input.runtime_events.as_slice(),
                        [RuntimeEvent::Quit]
                    ) =>
                {
                    attachment_ending = Some(AttachmentEnding::TerminalGone);
                    break;
                }
                Incoming::Input(terminal_input) => {
                    if handle_terminal_input_event(
                        client,
                        uplink,
                        cell_size_query,
                        last_mouse_frame.as_ref(),
                        screen.find_shown_frame(),
                        *terminal_input,
                        &mut sent_border_moves,
                        &mut pending_mouse_actions,
                    )
                    .is_break()
                    {
                        attachment_ending = Some(leave_after_quit(uplink));
                        break;
                    }
                }
                // The answer of an attempt that another one overtook. A join it
                // holds leaves the session as it drops.
                Incoming::RejoinAttemptEnded { .. } => {}
                Incoming::SessionMove(session_move_report) => {
                    attachment_ending = uplink
                        .session_mover
                        .handle_report(client, session_move_report);
                    if attachment_ending.is_some() {
                        break;
                    }
                }
                Incoming::NetworkChanged => has_network_changed = true,
                Incoming::PasteUpload(paste_upload_event) => {
                    uplink.handle_paste_upload_event(client, paste_upload_event);
                }
                Incoming::DownloadAttemptEnded(ended_download_attempt) => {
                    uplink.handle_ended_download_attempt(client, *ended_download_attempt);
                }
                Incoming::ForwardWorkerReport(forward_worker_report) => {
                    uplink.handle_forward_worker_report(
                        client,
                        &mut viewer_open_requests,
                        current_connection_index,
                        *forward_worker_report,
                    );
                }
                Incoming::ConfigFilesRead(config_files_read) => {
                    viewer_config_watch::apply_config_files_read(client, *config_files_read);
                    uplink.local_echo.set_local_echo_mode(
                        client.get_client_config().local_echo,
                        screen.find_newest_snapshot(),
                    );
                    apply_home_viewer_consent(
                        home,
                        client,
                        uplink,
                        current_connection_index,
                        &mut viewer_open_requests,
                        &mut viewer_socket_requests,
                        &mut clipboard_read_requests,
                    );
                    forward_start_requests.refuse_without_permission(uplink, client);
                }
                Incoming::ViewerOpenFinished {
                    connection_index,
                    open_on_viewer_request_id,
                    outcome,
                    trust_failure_detail,
                } => {
                    viewer_open_request::post_trust_failure(
                        client,
                        trust_failure_detail.as_deref(),
                    );
                    if connection_index == current_connection_index {
                        uplink.send_request(IpcRequestKind::OpenOnViewerAnswer {
                            open_on_viewer_request_id,
                            outcome,
                        });
                    }
                }
                Incoming::ClickedOpenFinished {
                    failure_text,
                    trust_failure_detail,
                } => {
                    viewer_open_request::post_trust_failure(
                        client,
                        trust_failure_detail.as_deref(),
                    );
                    if let Some(failure_text) = failure_text {
                        pane_link_click::post_clicked_failure(client, &failure_text);
                    }
                }
                Incoming::ViewerOpenNeedsProgramConsent {
                    viewer_open_job,
                    programs,
                    trust_failure_detail,
                } => {
                    viewer_open_request::post_trust_failure(
                        client,
                        trust_failure_detail.as_deref(),
                    );
                    viewer_open_requests.ask_about_programs(
                        uplink,
                        client,
                        current_connection_index,
                        *viewer_open_job,
                        programs,
                    );
                }
                Incoming::SshAgentProbeEnded => {
                    forward_start_requests.take_ssh_agent_probe_answers(uplink, client, home);
                }
                Incoming::SessionFolder(session_folder_report) => {
                    uplink.handle_session_folder_report(client, *session_folder_report);
                }
                Incoming::SessionList {
                    serial,
                    machine_index,
                    update,
                } => uplink
                    .session_list_link
                    .apply_update(client, serial, machine_index, update),
                // The pass ends with the refresh that paints the result.
                Incoming::ImageOutputReady => {}
            }
            screen.set_held_image_byte_count(uplink.image_cache.compute_held_image_byte_count());
        }
        let link_checked_at = Instant::now();
        let is_link_dead = attachment_ending.is_none()
            && uplink.is_link_dead(has_network_changed, link_checked_at);
        if is_link_dead {
            attachment_ending = Some(AttachmentEnding::ConnectionDied);
        }
        client.set_no_answer_seconds(
            uplink
                .link_check
                .as_ref()
                .and_then(|link_check| link_check.find_no_answer_seconds(link_checked_at)),
        );
        if let Some(attachment_ending) = attachment_ending {
            // The floating pane tray and the notification center end with the
            // link. The local input modes still on after that are the ones the
            // next Attach names.
            client.close_link_bound_input_modes();
            // The session refused every open request of this connection when
            // its client record went.
            viewer_open_requests.drop_waiting_opens(client);
            viewer_socket_requests.drop_viewer_sockets(client);
            clipboard_read_requests.drop_clipboard_reads(client);
            forward_start_requests.drop_forward_start_questions(client);
            let placement_preview_target = client.find_placement_preview_target();
            let painted_input_view = client.get_painted_input_view();
            let is_viewer_local_input_mode_on = client.find_viewer_local_input_mode().is_some();
            // The frame that waits to be painted came from the connection that
            // ended and was never on the screen: the next connection's first
            // frame takes its place.
            screen.pending_snapshot = None;
            screen.predicted_echo = None;
            // Dials the server again, for a session on another machine with
            // `remote-reconnect` on.
            let attempt_redial: Option<AttemptRejoin> = match home {
                Home::Remote {
                    saved_server_handle,
                } if client.get_client_config().should_reconnect_remote_session => {
                    let redial_server_handle = saved_server_handle.clone();
                    let redial_resume_token = resume_token.clone();
                    let redial_remote_servers = client.get_client_config().remote_servers.clone();
                    let redial_should_show_system_notifications = client
                        .get_client_config()
                        .notifications
                        .should_show_system_notifications;
                    let cell_size = cell_size_query.get_current_cell_size();
                    Some(Arc::new(move |is_superseded: &AtomicBool| {
                        build_redial_answer(
                            dial_remote(
                                &redial_server_handle,
                                &SessionSelector::SessionId(session_id),
                                None,
                                redial_resume_token.as_ref(),
                                attach_settings,
                                cell_size,
                                placement_preview_target,
                                painted_input_view,
                                is_viewer_local_input_mode_on,
                                &redial_remote_servers,
                                redial_should_show_system_notifications,
                                remote_link_timeout_ms,
                                is_superseded,
                                None,
                                None,
                                None,
                            ),
                            client_id,
                            redial_resume_token.as_ref(),
                        )
                    }))
                }
                _ => None,
            };
            let (link_recovery, attempt_rejoin): (LinkRecovery, AttemptRejoin) =
                match (attachment_ending, &attempt_redial) {
                    // The session is replacing its own process image. The terminal
                    // keeps every mode it is in and the screen is left alone; the
                    // session's first frame on the new connection paints the panes
                    // again.
                    (AttachmentEnding::Restarting, _) => {
                        let rejoin_home = home.clone();
                        let rejoin_connection_token = connection_token.clone();
                        let rejoin_resume_token = resume_token.clone();
                        let rejoin_remote_servers =
                            client.get_client_config().remote_servers.clone();
                        let rejoin_should_show_system_notifications = client
                            .get_client_config()
                            .notifications
                            .should_show_system_notifications;
                        let cell_size = cell_size_query.get_current_cell_size();
                        (
                            LinkRecovery::RestartRejoin,
                            Arc::new(
                                move |is_superseded: &AtomicBool| match reconnect_after_restart(
                                    &rejoin_home,
                                    session_id,
                                    client_id,
                                    &rejoin_connection_token,
                                    rejoin_resume_token.as_ref(),
                                    attach_settings,
                                    cell_size,
                                    placement_preview_target,
                                    painted_input_view,
                                    is_viewer_local_input_mode_on,
                                    &rejoin_remote_servers,
                                    rejoin_should_show_system_notifications,
                                    remote_link_timeout_ms,
                                    is_superseded,
                                ) {
                                    Ok(joined_session) => RejoinAnswer::Joined(Box::new(
                                        JoinedSessionGuard::from_joined_session(joined_session),
                                    )),
                                    Err(restart_ending) => RejoinAnswer::Ended(restart_ending),
                                },
                            ),
                        )
                    }
                    // The link to a session on a server broke: the viewer dials that
                    // server again, at once when the network changed.
                    (AttachmentEnding::ConnectionDied, Some(attempt_redial)) => {
                        let mut redial_schedule =
                            RedialSchedule::from_link_drop_at(link_checked_at);
                        if is_link_dead || has_network_changed {
                            redial_schedule.dial_at_once(link_checked_at);
                        }
                        (
                            LinkRecovery::Redial(redial_schedule),
                            Arc::clone(attempt_redial),
                        )
                    }
                    (attachment_ending, _) => break attachment_ending,
                };
            // The last request on this connection. The queue is written in
            // order, so it leaves behind every key already on it, and the
            // writer thread ends once it has written it. This viewer attaches
            // again.
            uplink.send_request(IpcRequestKind::Leaving { is_returning: true });
            let _ = uplink.drain_request_queue(Instant::now());
            client.prepare_placement_reconciliation();
            uplink.note_link_lost(client);
            if is_link_dead {
                uplink.end_silent_connections();
            }
            let leftover_events: Vec<Incoming> = incoming_batch_events
                .chain(deferred_incoming_event.take())
                .collect();
            let joined_session = match run_without_link(
                home,
                link_recovery,
                leftover_events,
                &attempt_rejoin,
                attempt_redial.as_ref(),
                network_watch.as_ref(),
                client,
                screen,
                last_mouse_frame.as_ref(),
                uplink,
                terminal_writer,
                cell_size_query,
                &mut clipboard_read_requests,
                &mut clipboard_copies,
                &incoming_sender,
                &incoming_receiver,
            ) {
                Ok(joined_session) => joined_session,
                Err(no_link_ending) => break no_link_ending,
            };
            let attach_answer = joined_session.attach_answer;
            let is_same_client = attach_answer.client_id == client_id;
            if !is_same_client {
                tracing::warn!(
                    %session_id,
                    "the session did not hand this client back; this viewer goes on as the new client it minted"
                );
            }
            client_id = attach_answer.client_id;
            uplink.can_find_pane_links = attach_answer.client_origin.has_whole_machine_grant();
            uplink.session_os_family = attach_answer.session_os_family;
            connection_token = joined_session.connection_token;
            resume_token = attach_answer.resume_token;
            client.set_client_id(client_id);
            apply_session_notification_queue(
                client,
                session_id,
                &attach_answer.notification_queue,
                &attach_answer.held_panes,
                &|pane_id| screen.is_pane_content_drawn(pane_id),
            );
            client.end_mouse_gestures();
            pending_mouse_actions.clear();
            // The panes the old frame placed may be gone. Mouse events wait for
            // the new connection's first frame to be placed against.
            last_mouse_frame = None;
            current_connection_index += 1;
            uplink.image_cache.clear_image_cache();
            held_copy_parts = clipboard_copy::HeldCopyParts::default();
            let (reader, link_check) =
                start_link_check(joined_session.reader, joined_session.local_address);
            uplink.link_check = link_check;
            spawn_frame_reader(reader, current_connection_index, incoming_sender.clone());
            uplink.start_connection(
                spawn_uplink_writer(joined_session.writer),
                placement_preview_target,
                is_viewer_local_input_mode_on,
                joined_session.attach_viewer_consent,
            );
            apply_home_viewer_consent(
                home,
                client,
                uplink,
                current_connection_index,
                &mut viewer_open_requests,
                &mut viewer_socket_requests,
                &mut clipboard_read_requests,
            );
            let locally_measured_cell_size = terminal::read_local_cell_size();
            report_terminal_size_with_cell_size(
                client,
                uplink,
                cell_size_query,
                locally_measured_cell_size,
            );
            if let Some(is_terminal_focused) = client.find_reported_terminal_focus() {
                uplink.send_terminal_focus(is_terminal_focused);
            }
            uplink.take_rejoin_answer(
                client,
                attach_answer.session_uptime,
                joined_session.attach_answered_at,
                attach_answer.last_taken_request_id,
                joined_session.server_access,
                joined_session.transfer_ticket,
            );
            // The new connection numbers its rounds from the start, so no
            // answer to a border move written on the old one can arrive. The
            // next move asks for its whole distance from the drag anchor.
            sent_border_moves.clear();
            // The next pass sends the new link's first `Ping`.
            next_ping_at = next_ping_at.map(|_| Instant::now());
            screen.reset_connection();
            screen.set_held_image_byte_count(uplink.image_cache.compute_held_image_byte_count());
            if let Err(io_error) = screen.update_shift_mouse_capture(client, terminal_writer) {
                tracing::warn!(%io_error, "could not update Shift mouse reporting");
                break AttachmentEnding::TerminalGone;
            }
            continue;
        }
        uplink.session_mover.send_waiting_marker();
        let current_time = Instant::now();
        viewer_socket_requests.expire_viewer_socket_questions(uplink, client, current_time);
        clipboard_read_requests.expire_clipboard_reads(uplink, client, current_time);
        forward_start_requests.expire_forward_start_questions(uplink, client, current_time);
        viewer_socket_requests.expire_ended_forward_ssh_agent_streams(uplink, current_time);
        if next_ping_at.is_some_and(|ping_due_at| current_time >= ping_due_at) {
            let heartbeat_request = uplink.local_echo.build_heartbeat_request();
            uplink.send_request(heartbeat_request);
            next_ping_at = Some(current_time + ping_interval);
        }
        uplink.expire_paste_upload_timers(client, current_time);
        uplink.post_due_access_end_warning(client);
        uplink.expire_download_timers(client, current_time);
        uplink.expire_link_click(current_time);
        // The input timers run at the clock only once every input event the
        // input thread read has reached this loop.
        if let Some(input_judge_time) = client.get_input_read_clock().find_input_judge_time() {
            if expire_input_timers(
                client,
                uplink,
                last_mouse_frame.as_ref(),
                &mut sent_border_moves,
                &mut pending_mouse_actions,
                input_judge_time,
            )
            .is_break()
            {
                break leave_after_quit(uplink);
            }
        }
        uplink.apply_waiting_edit_answers(client);
        // Every pass ends here, whether or not it drew a frame: the events it
        // handled may have moved the viewer after that frame was drawn.
        screen.set_cell_size(cell_size_query.get_current_cell_size());
        screen.predicted_echo = uplink.local_echo.build_predicted_echo(Instant::now());
        if let Some(mouse_frame) = screen.refresh_at(
            client,
            last_mouse_frame
                .as_ref()
                .map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id),
            Instant::now(),
        ) {
            adopt_painted_mouse_frame(client, &mut last_mouse_frame, mouse_frame);
        }
        uplink.note_session_name(last_mouse_frame.as_ref());
        uplink.apply_download_answers(client);
        viewer_open_requests.apply_viewer_open_answers(uplink, client);
        viewer_socket_requests.apply_viewer_socket_answers(uplink, client);
        forward_start_requests.apply_forward_start_answers(uplink, client, home);
        if let Some(asked_move) = client.take_move_request_answer().and_then(|is_allowed| {
            uplink
                .session_mover
                .answer_move_question(client, is_allowed)
        }) {
            if let Some(move_ending) = uplink.session_mover.start_move(
                client,
                session_move::MoveRequest {
                    home: asked_move.home,
                    target: session_move::MoveTarget::Session(asked_move.session_selector),
                    tab_id: None,
                    target_label: asked_move.target_label,
                    attach_settings,
                    cell_size: cell_size_query.get_current_cell_size(),
                    config_directory: config_directory.map(Path::to_path_buf),
                },
                incoming_sender.clone(),
            ) {
                break move_ending;
            }
        }
        if let Some(started_save_thread) = remote_action_question::start_remote_action_save(
            client,
            home,
            config_directory,
            &incoming_sender,
        ) {
            remote_action_save_thread = Some(started_save_thread);
        }
        clipboard_read_requests.apply_clipboard_read_answers(uplink, client, current_time);
        if let Some(released_ending) = session_list_link::sync_session_list(
            client,
            uplink,
            &session_list_link::SessionListPass {
                home,
                session_id,
                mouse_frame: last_mouse_frame.as_ref(),
                attach_settings,
                cell_size: cell_size_query.get_current_cell_size(),
                config_directory,
                incoming_sender: &incoming_sender,
            },
        ) {
            break released_ending;
        }
        // The placement target and the local input mode are read after the
        // refresh. A waiting frame that the refresh paints can end a local
        // input mode.
        uplink.send_placement_preview_target(client.find_placement_preview_target());
        uplink.send_viewer_local_input_mode(client.find_viewer_local_input_mode().is_some());
        if let Err(io_error) = screen.update_shift_mouse_capture(client, terminal_writer) {
            tracing::warn!(%io_error, "could not update Shift mouse reporting");
            break AttachmentEnding::TerminalGone;
        }
        // A capture that a key or a painted frame ended outside a mouse event
        // owes its program a release, which joins this pass's round.
        queue_mouse_actions(
            &mut pending_mouse_actions,
            client.take_mouse_capture_release().into_iter().collect(),
        );
        if uplink.waiting_link_click.is_none() {
            flush_mouse_round(uplink, &mut sent_border_moves, &mut pending_mouse_actions);
        }
        // The last request of the pass reports the last painted update it
        // applied.
        if let Some(update_sequence) = applied_update_sequence {
            uplink.send_request(IpcRequestKind::PaintedUpdate { update_sequence });
        }
    };
    let mut attachment_ending = attachment_ending;
    if let AttachmentEnding::SwitchSession(moved_session) = &mut attachment_ending {
        // A drag ends on the session it started on.
        moved_session.is_terminal_focused = client.find_reported_terminal_focus();
        client.end_mouse_gestures();
        pending_mouse_actions.clear();
        queue_mouse_actions(
            &mut pending_mouse_actions,
            client.take_mouse_capture_release().into_iter().collect(),
        );
        flush_mouse_round(uplink, &mut sent_border_moves, &mut pending_mouse_actions);
        let left_session_name = &uplink.session_name;
        if uplink.paste_upload.is_uploading() {
            moved_session.notices.push(format!(
                "The upload to session {left_session_name} stopped when this terminal left it. Drop the file again in that session."
            ));
        }
        if uplink.pane_download.is_receiving() {
            moved_session.notices.push(format!(
                "A download from session {left_session_name} stopped when this terminal left it. Start it again there."
            ));
        }
        if client.has_waiting_question() {
            moved_session.notices.push(format!(
                "Session {left_session_name} asked a question that has no answer yet. Join it again to answer."
            ));
        }
    }
    // The forwards end before another session, or the koshi build this terminal
    // starts next, takes their ports.
    if matches!(
        attachment_ending,
        AttachmentEnding::TerminalGone
            | AttachmentEnding::SwitchSession { .. }
            | AttachmentEnding::RemoteRefusedThisBuild { .. }
    ) && !uplink.end_all_forwards(Instant::now() + MAX_QUIT_WRITE_WAIT_DURATION)
    {
        tracing::warn!("the forward worker did not end its forwards in time; leaving anyway");
    }
    // A viewer whose terminal went away, or that the session moved to another
    // session, does not attach again: its last request says so. A link this
    // loop already left takes nothing.
    if matches!(
        attachment_ending,
        AttachmentEnding::TerminalGone | AttachmentEnding::SwitchSession { .. }
    ) {
        uplink.send_request(IpcRequestKind::Leaving {
            is_returning: false,
        });
        if !uplink.drain_request_queue(Instant::now() + MAX_QUIT_WRITE_WAIT_DURATION) {
            tracing::warn!("the connection did not take the leave in time; leaving without it");
        }
    }
    clipboard_copies.finish_host_writes(terminal_writer);
    // An answer given in the pass that ended the loop starts its save here. The
    // save ends before this process does. With the receiver gone, a save that
    // reports its failure does not wait for room in the channel.
    if let Some(started_save_thread) = remote_action_question::start_remote_action_save(
        client,
        home,
        config_directory,
        &incoming_sender,
    ) {
        remote_action_save_thread = Some(started_save_thread);
    }
    drop(incoming_receiver);
    if let Some(remote_action_save_thread) = remote_action_save_thread {
        if remote_action_save_thread.join().is_err() {
            tracing::warn!("the save of the answer about this server panicked");
        }
    }
    attachment_ending
}

/// Add `first_incoming_event` to the attachment-loop batch up to its limit.
fn build_incoming_batch(
    first_incoming_event: Option<Incoming>,
    incoming_receiver: &mpsc::Receiver<Incoming>,
) -> (Vec<Incoming>, Option<Incoming>) {
    let mut incoming_batch_events: Vec<Incoming> = first_incoming_event.into_iter().collect();
    let mut incoming_image_byte_count = incoming_batch_events
        .iter()
        .map(compute_incoming_image_byte_count)
        .sum::<usize>();
    while incoming_batch_events.len() < MAX_INCOMING_EVENT_COUNT_PER_PASS {
        let Ok(next_incoming_event) = incoming_receiver.try_recv() else {
            break;
        };
        let next_image_byte_count = compute_incoming_image_byte_count(&next_incoming_event);
        if !incoming_batch_events.is_empty()
            && incoming_image_byte_count.saturating_add(next_image_byte_count)
                > MAX_INCOMING_IMAGE_BYTE_COUNT_PER_BATCH
        {
            return (incoming_batch_events, Some(next_incoming_event));
        }
        incoming_image_byte_count = incoming_image_byte_count.saturating_add(next_image_byte_count);
        incoming_batch_events.push(next_incoming_event);
        if incoming_image_byte_count >= MAX_INCOMING_IMAGE_BYTE_COUNT_PER_BATCH {
            break;
        }
    }
    (incoming_batch_events, None)
}

/// Return the RGBA byte cost of one queued image chunk: its chunk byte
/// count. Every other event costs `0`.
fn compute_incoming_image_byte_count(incoming_event: &Incoming) -> usize {
    match incoming_event {
        Incoming::ImageChunk {
            image_chunk_frame, ..
        } => image_chunk_frame.get_chunk_bytes().len(),
        Incoming::Frame { .. }
        | Incoming::Painted { .. }
        | Incoming::Input(_)
        | Incoming::SessionMove(_)
        | Incoming::RejoinAttemptEnded { .. }
        | Incoming::NetworkChanged
        | Incoming::PasteUpload(_)
        | Incoming::DownloadAttemptEnded(_)
        | Incoming::ForwardWorkerReport(_)
        | Incoming::ConfigFilesRead(_)
        | Incoming::ImageOutputReady
        | Incoming::SessionList { .. }
        | Incoming::ViewerOpenFinished { .. }
        | Incoming::ClickedOpenFinished { .. }
        | Incoming::ViewerOpenNeedsProgramConsent { .. }
        | Incoming::SshAgentProbeEnded
        | Incoming::SessionFolder(_)
        | Incoming::ViewerSocketFrame { .. }
        | Incoming::ViewerSocketLocalBytes { .. }
        | Incoming::ViewerSocketLocalEnded { .. }
        | Incoming::ViewerSocketLocalWriterFinished { .. }
        | Incoming::RemoteServerListSaveFinished { .. }
        | Incoming::RemoteActionSaveFailed { .. }
        | Incoming::ViewerSocketLocalConnectFinished { .. }
        | Incoming::ClipboardReadFinished { .. }
        | Incoming::HostClipboardWriteEnded => 0,
    }
}

/// Open one connection into the session `session_selector` names in `home` and join it as
/// a client.
///
/// On this machine the session's endpoint file names the socket and holds the
/// token the Hello presents, and a display name is resolved by the router
/// first. A session with no endpoint file in the runtime directory is looked
/// up in `shared_sessions_base_directory`, the shared directory the
/// attachment's `koshi.kdl` names. A home that names another user's id reads
/// only that user's folder of the shared directory. A session of this user's
/// that refuses this build's protocol version is dialed again once it has
/// restarted, and one that refuses the connection token is dialed again once
/// it advertises another, as
/// [`run_session_exchange_with_restart_wait`](ipc_client::run_session_exchange_with_restart_wait)
/// states. One that refuses the join while it replaces its process image, or
/// whose connection ends while its resume file shows it doing so, is dialed
/// again over the endpoint its new image advertises, as
/// [`run_session_exchange_across_restart`](ipc_client::run_session_exchange_across_restart)
/// states. On a server the whole admission runs — TLS with the check of the
/// certificate against the fingerprint the saved server at the home's address
/// holds in the saved-server store now, the secret it holds, and the scope
/// check on the session asked for — and the server resolves the name
/// against the sessions that secret reaches. A server whose router answers
/// that it is restarting, or whose session refuses the join while it replaces
/// its process image, is dialed again, as
/// [`dial_through_router_restart`](remote_client::dial_through_router_restart)
/// states, for up to [`RESTART_WINDOW_DURATION`].
///
/// On a server, a line on stderr names the stage of the first dial while it
/// runs, and the line is erased once `dial_session` returns
/// ([`ProgressLine`]).
///
/// `opened_connection` is a connection to the server of `home` that is already
/// admitted. The join runs over it. If it cannot be reached before the
/// `Commit` of the join, a new connection is dialed.
///
/// With `rejoin_claim`, the Attach names its client id and presents its resume
/// token, on this machine and on a server alike. The session hands that
/// client back when it still holds the record, no attach has claimed the
/// record since the swap, and the token proves the claim, and mints a new
/// client otherwise: the claim never makes the dial fail.
///
/// # Errors
/// What the last dial gives. A connection that ends after the `Commit` of the
/// join gives [`CliError::IpcUnavailable`], as one that ends before it does.
/// Example: `IPC unavailable: ipc peer disconnected`.
#[allow(clippy::too_many_arguments)]
fn dial_session(
    home: &Home,
    session_selector: &SessionSelector,
    rejoin_claim: Option<&RejoinClaim>,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    shared_sessions_base_directory: Option<&Path>,
    remote_link_timeout_ms: u32,
    remote_servers: &[RemoteServerConfig],
    should_show_system_notifications: bool,
    mut opened_connection: Option<(RemoteLink, SavedServer)>,
    should_show_progress: bool,
    dial_stop: Option<&TransferStop>,
) -> Result<JoinedSession, CliError> {
    let is_dial_stopped =
        || dial_stop.is_some_and(|dial_stop| dial_stop.get_stop_flag().load(Ordering::SeqCst));
    // A stopped dial is not dialed again.
    let build_stopped_error = || CliError::Runtime {
        detail: String::from("the dial was stopped"),
    };
    let never_superseded = AtomicBool::new(false);
    let resume_client_id = rejoin_claim.map(|rejoin_claim| rejoin_claim.client_id);
    let resume_token = rejoin_claim.map(|rejoin_claim| &rejoin_claim.resume_token);
    let dial_result = match home {
        Home::Local {
            runtime_directory,
            owner_user_id,
        } => {
            // The router turns a display name into a session's address before
            // this terminal joins it, and every dial after the first names the
            // session by id.
            let session_id = match session_selector {
                SessionSelector::SessionId(session_id) => *session_id,
                SessionSelector::SessionName(session_name) => {
                    lookup_session_address(runtime_directory, session_name)?.session_id
                }
            };
            ipc_client::run_session_exchange_across_restart(
                runtime_directory,
                owner_user_id.and(shared_sessions_base_directory),
                session_id,
                *owner_user_id,
                None,
                |endpoint| {
                    if is_dial_stopped() {
                        return Err(build_stopped_error());
                    }
                    let connection = ipc_client::connect_to_session(endpoint, session_id, None)?;
                    if let Some(dial_stop) = dial_stop {
                        let connection_closer =
                            connection
                                .create_connection_closer()
                                .map_err(|closer_error| CliError::Runtime {
                                    detail: closer_error.to_string(),
                                })?;
                        dial_stop.register_attempt_connection_closer(connection_closer);
                    }
                    let (mut reader, mut writer) = connection.split();
                    let attach_answer = join_session(
                        &mut reader,
                        &mut writer,
                        &endpoint.connection_token,
                        resume_client_id,
                        resume_token,
                        attach_settings,
                        cell_size,
                        None,
                        None,
                        false,
                        ViewerConsent {
                            can_server_act_on_viewer: false,
                            should_auto_forward_ports: false,
                            can_server_write_clipboard: true,
                            should_show_system_notifications,
                        },
                        None,
                        dial_stop,
                    )
                    .map_err(|join_error| {
                        if is_dial_stopped() {
                            build_stopped_error()
                        } else {
                            CliError::from(join_error)
                        }
                    })?;
                    Ok(JoinedSession {
                        reader,
                        writer,
                        connection_token: endpoint.connection_token.clone(),
                        attach_answer,
                        attach_answered_at: MachineUptime::read(),
                        transfer_ticket: None,
                        attach_viewer_consent: ViewerConsent {
                            can_server_act_on_viewer: false,
                            should_auto_forward_ports: false,
                            can_server_write_clipboard: true,
                            should_show_system_notifications,
                        },
                        local_address: None,
                        server_access: None,
                    })
                },
            )
        }
        Home::Remote {
            saved_server_handle,
        } => {
            let mut dial_progress_line = should_show_progress.then(ProgressLine::from_stderr);
            let mut dial_over = |connection: Option<(RemoteLink, SavedServer)>| {
                if is_dial_stopped() {
                    return Err(DialError::Refused(build_stopped_error()));
                }
                dial_remote(
                    saved_server_handle,
                    session_selector,
                    resume_client_id,
                    resume_token,
                    attach_settings,
                    cell_size,
                    None,
                    None,
                    false,
                    remote_servers,
                    should_show_system_notifications,
                    remote_link_timeout_ms,
                    dial_stop.map_or(&never_superseded, TransferStop::get_stop_flag),
                    dial_stop,
                    dial_progress_line.as_mut(),
                    connection,
                )
                .map_err(|dial_error| {
                    if is_dial_stopped() {
                        DialError::Refused(build_stopped_error())
                    } else {
                        dial_error
                    }
                })
            };
            // A join over the opened connection that fails before its `Commit`
            // left dials a new connection.
            let dial_connection = || {
                let Some(connection) = opened_connection.take() else {
                    return dial_over(None);
                };
                match dial_over(Some(connection)) {
                    Err(DialError::Unreachable(dial_failure))
                        if !matches!(dial_failure, CliError::CommittedRequestUnanswered { .. }) =>
                    {
                        dial_over(None)
                    }
                    dial_result => dial_result,
                }
            };
            let dial_result = match rejoin_claim {
                Some(_) => dial_after_relaunch(RESTART_WINDOW_DURATION, dial_connection),
                None => remote_client::dial_through_router_restart(
                    RESTART_WINDOW_DURATION,
                    dial_connection,
                ),
            };
            dial_result.map_err(CliError::from)
        }
    };
    dial_result.map_err(|dial_error| match dial_error {
        CliError::CommittedRequestUnanswered { detail } => CliError::IpcUnavailable { detail },
        dial_error => dial_error,
    })
}

/// Run `dial_connection` for a terminal that came back after a restart into
/// another koshi build, and dial again until the server answers, on the pauses
/// of [`RedialSchedule`]: 2 seconds after the first failed dial, then 4, 8, and
/// 8. Ctrl+C ends the wait with the process.
///
/// A dial that is [`DialError::Unreachable`] or [`DialError::Restarting`] is
/// dialled again. So is a [`DialError::Refused`] that says the server or the
/// session runs another release ([`CliError::OutdatedServer`],
/// [`CliError::ProtocolVersionRefused`]), until `restart_window_duration` has
/// passed since the first one: a server whose program file was replaced restarts
/// into it once it gets such a dial.
///
/// # Errors
/// Every other [`DialError::Refused`], at once. The last refusal that names
/// another release, once `restart_window_duration` has passed.
fn dial_after_relaunch<Joined>(
    restart_window_duration: Duration,
    mut dial_connection: impl FnMut() -> Result<Joined, DialError>,
) -> Result<Joined, DialError> {
    let dialled_at = Instant::now();
    let mut redial_schedule = RedialSchedule::from_link_drop_at(dialled_at)
        .with_maximum_retry_wait(MAX_UNATTENDED_REDIAL_WAIT_DURATION);
    redial_schedule.dial_at_once(dialled_at);
    redial_schedule.start_due_dial(dialled_at);
    let mut server_restart_deadline = None;
    loop {
        let dial_error = match dial_connection() {
            Ok(joined) => return Ok(joined),
            Err(dial_error) => dial_error,
        };
        let dial_failed_at = Instant::now();
        let is_dial_worth_repeating = match &dial_error {
            DialError::Unreachable(_) | DialError::Restarting(_) => true,
            DialError::Refused(
                CliError::OutdatedServer { .. } | CliError::ProtocolVersionRefused { .. },
            ) => {
                dial_failed_at
                    < *server_restart_deadline
                        .get_or_insert(dial_failed_at + restart_window_duration)
            }
            DialError::Refused(_) => false,
        };
        if !is_dial_worth_repeating {
            return Err(dial_error);
        }
        redial_schedule.schedule_next_dial(dial_failed_at);
        redial_schedule.wait_for_next_dial();
    }
}

/// The block of `remote_servers` that names `saved_server`: its
/// `server_reference` equals the server's name with its surrounding whitespace
/// removed, or one of the server's addresses when the server has no name. A
/// name of whitespace alone is no name.
fn find_remote_server_config<'a>(
    remote_servers: &'a [RemoteServerConfig],
    saved_server: &SavedServer,
) -> Option<&'a RemoteServerConfig> {
    let config_server_name = find_config_server_name(saved_server.server_name.as_deref());
    remote_servers.iter().find(|remote_server_config| {
        let server_reference = remote_server_config.server_reference.as_str();
        match config_server_name {
            Some(config_server_name) => config_server_name == server_reference,
            None => saved_server.server_addresses.has_address(server_reference),
        }
    })
}

/// `server_name` as a `remote-server` block of `koshi.kdl` names it: with its
/// surrounding whitespace removed. `None` for no name and for a name of
/// whitespace alone. Example: `" desk "` gives `desk`.
fn find_config_server_name(server_name: Option<&str>) -> Option<&str> {
    server_name
        .map(str::trim)
        .filter(|config_server_name| !config_server_name.is_empty())
}

/// The name that a `remote-server` block of `koshi.kdl` gives `saved_server`:
/// the one `remote_server_config`, the block that names the server, holds,
/// else the saved name ([`find_config_server_name`]), else the server's first
/// address.
fn resolve_config_server_reference(
    remote_server_config: Option<&RemoteServerConfig>,
    saved_server: &SavedServer,
) -> String {
    if let Some(remote_server_config) = remote_server_config {
        return remote_server_config.server_reference.clone();
    }
    find_config_server_name(saved_server.server_name.as_deref())
        .unwrap_or_else(|| saved_server.server_addresses.get_first_address())
        .to_string()
}

/// Whether this terminal shows a program notification that the session of
/// `home` relays, as `viewer_consent` says: with
/// `should_show_system_notifications`, and for a session on another machine
/// with `can_server_act_on_viewer` too.
fn can_show_relayed_notification(home: &Home, viewer_consent: &ViewerConsent) -> bool {
    if !viewer_consent.should_show_system_notifications {
        return false;
    }
    match home {
        Home::Local { .. } => true,
        Home::Remote { .. } => viewer_consent.can_server_act_on_viewer,
    }
}

/// The saved server of `home` as the store holds it now
/// ([`SavedServerHandle::refresh_saved_server`]). `None` for a local home and
/// for a store that gives no such server.
fn find_home_saved_server(home: &Home) -> Option<SavedServer> {
    match home {
        Home::Remote {
            saved_server_handle,
        } => saved_server_handle.refresh_saved_server().ok(),
        Home::Local { .. } => None,
    }
}

/// What the session is allowed on this machine: `remote_server_config`, the
/// block that names its server, lets it act on this machine when its
/// `can_server_act_on_viewer` is `Some(true)`, and lets it forward its ports
/// when it also holds `should_auto_forward_ports`. `None`, for a local session
/// and for a server that no block names, allows neither. The copies of its
/// programs reach this terminal's clipboard unless the block holds
/// `can_server_write_clipboard` `false`.
/// `should_show_system_notifications` goes in as given.
fn build_viewer_consent(
    remote_server_config: Option<&RemoteServerConfig>,
    should_show_system_notifications: bool,
) -> ViewerConsent {
    let allowing_config =
        remote_server_config.filter(|config| config.can_server_act_on_viewer == Some(true));
    ViewerConsent {
        can_server_act_on_viewer: allowing_config.is_some(),
        should_auto_forward_ports: allowing_config
            .is_some_and(|config| config.should_auto_forward_ports),
        can_server_write_clipboard: remote_server_config
            .is_none_or(|config| config.can_server_write_clipboard),
        should_show_system_notifications,
    }
}

/// What the session of `home` is allowed on this machine
/// ([`build_viewer_consent`]), with `saved_server` the server the store gives
/// for `home` ([`find_home_saved_server`]). A remote home whose server the
/// store does not give is allowed nothing but the system notifications of
/// `client_config`.
fn build_home_viewer_consent(
    home: &Home,
    saved_server: Option<&SavedServer>,
    client_config: &ClientConfig,
) -> ViewerConsent {
    let should_show_system_notifications =
        client_config.notifications.should_show_system_notifications;
    if matches!(home, Home::Remote { .. }) && saved_server.is_none() {
        return ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: false,
            should_show_system_notifications,
        };
    }
    build_viewer_consent(
        saved_server.and_then(|saved_server| {
            find_remote_server_config(&client_config.remote_servers, saved_server)
        }),
        should_show_system_notifications,
    )
}

/// Send the session what `client`'s running config allows the server of
/// `home` on this machine ([`build_home_viewer_consent`]), and apply it to the
/// open requests, the viewer socket requests and the clipboard read requests
/// of `connection_index`. A config that holds an answer for the server
/// removes the question whether the server may act on this machine.
fn apply_home_viewer_consent(
    home: &Home,
    client: &mut Client,
    uplink: &mut Uplink,
    connection_index: u64,
    viewer_open_requests: &mut viewer_open_request::ViewerOpenRequests,
    viewer_socket_requests: &mut viewer_socket_request::ViewerSocketRequests,
    clipboard_read_requests: &mut clipboard_read_request::ClipboardReadRequests,
) {
    let client_config = client.get_client_config();
    let saved_server = find_home_saved_server(home);
    let has_stored_answer = saved_server
        .as_ref()
        .and_then(|saved_server| {
            find_remote_server_config(&client_config.remote_servers, saved_server)
        })
        .is_some_and(|config| config.can_server_act_on_viewer.is_some());
    let viewer_consent = build_home_viewer_consent(home, saved_server.as_ref(), client_config);
    if has_stored_answer {
        client.remove_remote_action_request_notification();
    }
    uplink.send_viewer_consent(viewer_consent);
    let can_server_act_on_viewer = viewer_consent.can_server_act_on_viewer;
    viewer_open_requests.update_viewer_access(
        uplink,
        client,
        connection_index,
        can_server_act_on_viewer,
    );
    viewer_socket_requests.update_viewer_access(
        uplink,
        client,
        connection_index,
        can_server_act_on_viewer,
    );
    clipboard_read_requests.update_viewer_access(
        uplink,
        client,
        connection_index,
        clipboard_read_request::can_home_receive_clipboard_reads(home, can_server_act_on_viewer),
    );
}

/// Post `forward_notice` on `client` as a core notification.
fn post_forward_notice(client: &mut Client, forward_notice: &automatic_forward::ForwardNotice) {
    client.post_core_notification(
        forward_notice.severity,
        &forward_notice.text,
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}

/// Dial the saved server `saved_server_handle` follows, ask it for the session
/// `session_selector` names, and join that session as a client: read the
/// server's record from the saved-server store, open the connection to the
/// first of its addresses that answers, with the secret and the certificate
/// fingerprint it holds, then [`join_remote_session`] over it. The join runs
/// under a deadline of [`remote_client::JOIN_TIMEOUT_DURATION`] after the
/// connection opens until the session answers `Prepared`. The `Commit` and its
/// answer then run under a deadline of the same length after the `Commit`
/// starts to be written.
///
/// Example — a server saved as `work` at `laptop.local:7654`, renamed `lab`
/// and given a new secret with `koshi join --invite` after the viewer joined, is
/// dialled with the new secret, and a refusal names `lab`.
///
/// `dial_progress_line`, when given, draws `connecting to <server>…` and
/// `authenticating…` while the connection opens
/// ([`remote_client::connect_saved_server`]), then `attaching…` while the
/// session joins this client.
///
/// `is_superseded` says that a newer dial took the place of this one, which
/// ends the join before its `Commit`. `dial_stop`, when given, keeps a handle
/// on the socket of a connection this dial opens
/// ([`remote_client::connect_saved_server`]).
///
/// # Errors
/// [`DialError::Refused`] carrying the [`CliError`] of the
/// [`SavedServerAtAddressError`]
/// that [`SavedServerHandle::refresh_saved_server`] gives when the store holds no
/// such server or cannot be read, and nothing is dialled.
///
/// `opened_connection` is a connection the server already admitted: the join
/// runs over it, and no connection is opened.
/// [`DialError::Unreachable`] when the connection could not be opened.
/// [`DialError::Refused`] when the saved record holds no certificate
/// fingerprint, the certificate the server presents is not the expected one,
/// the server does not admit the secret, or the remote protocol versions do not
/// overlap. Every error that [`join_remote_session`] returns.
#[allow(clippy::too_many_arguments)]
fn dial_remote(
    saved_server_handle: &SavedServerHandle,
    session_selector: &SessionSelector,
    resume_client_id: Option<ClientId>,
    resume_token: Option<&ConnectionToken>,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    placement_preview_target: Option<PanePlacementPreviewTarget>,
    painted_input_view: Option<PaintedInputView>,
    is_viewer_local_input_mode_on: bool,
    remote_servers: &[RemoteServerConfig],
    should_show_system_notifications: bool,
    remote_link_timeout_ms: u32,
    is_superseded: &AtomicBool,
    dial_stop: Option<&TransferStop>,
    mut dial_progress_line: Option<&mut ProgressLine>,
    opened_connection: Option<(RemoteLink, SavedServer)>,
) -> Result<JoinedSession, DialError> {
    let (remote_link, saved_server) = match opened_connection {
        Some((mut remote_link, saved_server)) => {
            let join_deadline = Some(Instant::now() + remote_client::JOIN_TIMEOUT_DURATION);
            remote_link.frame_reader.set_deadline(join_deadline);
            remote_link.frame_writer.set_deadline(join_deadline);
            (remote_link, saved_server)
        }
        None => {
            let stored_saved_server = saved_server_handle
                .refresh_saved_server()
                .map_err(|lookup_error| DialError::Refused(lookup_error.into()))?;
            remote_client::connect_saved_server(
                &stored_saved_server,
                Some(remote_client::JOIN_TIMEOUT_DURATION),
                dial_stop,
                dial_progress_line.as_deref_mut(),
            )?
        }
    };
    let server_access = ServerAccess {
        server_label: remote_client::format_saved_server_label(&saved_server),
        access_term: remote_link.access_term,
        admitted_at: MachineUptime::read(),
    };
    if let Some(dial_progress_line) = dial_progress_line {
        dial_progress_line.show_text(&format_dial_stage_text(DialStage::Attaching));
    }
    let viewer_consent = build_viewer_consent(
        find_remote_server_config(remote_servers, &saved_server),
        should_show_system_notifications,
    );
    let joined_session = join_remote_session(
        remote_link,
        &server_access.server_label,
        saved_server.connection_token,
        session_selector,
        resume_client_id,
        resume_token,
        attach_settings,
        cell_size,
        placement_preview_target,
        painted_input_view,
        is_viewer_local_input_mode_on,
        viewer_consent,
        remote_link_timeout_ms,
        is_superseded,
        dial_stop,
    )?;
    Ok(JoinedSession {
        server_access: Some(server_access),
        ..joined_session
    })
}

/// Join the session `session_selector` names, as a client, over `remote_link`:
/// an open connection to a server that admitted `connection_token`. The
/// returned session carries `connection_token`. A refusal of the join names
/// `server_label`, the saved name of the server, else its first address.
///
/// The serving machine presents that session's endpoint token and writes the
/// Hello on this client's behalf. The Attach and this client's own `Prepare`,
/// numbered `2`, go out together. Then the session server's answer to the
/// Hello is read, then the answer to the `Prepare`. A `Commit` numbered `3`
/// runs the attach. `resume_client_id` names the client record to come back as, and
/// `resume_token` is the secret the last attach minted, presented to get that
/// attach's view back. `placement_preview_target` is the placement target the
/// client previews, and is `None` on a first join. `painted_input_view` is the
/// input fields of the newest frame the client painted, which its screen
/// still shows, and is `None` on a first join. `is_viewer_local_input_mode_on`
/// says whether the client keeps its keys in a local input mode, and is
/// `false` on a first join.
///
/// The join runs under the deadline that `remote_link` holds until the
/// session answers `Prepared`. The `Commit` and its answer then run under a
/// deadline [`remote_client::JOIN_TIMEOUT_DURATION`] after the `Commit` starts
/// to be written. `remote_link_timeout_ms` goes up in the serving machine's
/// Attach and in the session's Attach. Until the session's answer to the
/// `Prepare`, then to the `Commit`, is read, a `Ping` numbered `2` goes up
/// every heartbeat interval of `remote_link_timeout_ms`
/// ([`compute_heartbeat_interval`]). Example: `3000` and a session that
/// answers the `Prepare` after 2.5 seconds send two `Ping` requests, at 1 and
/// 2 seconds. Once it reads the `Attached` answer, it writes
/// `AttachAnswerReceived`, numbered `4`. Once joined, the returned reader and
/// writer hold no deadline. Each socket read of the reader waits at most
/// `remote_link_timeout_ms` for the session's next byte, and each socket
/// write of the writer waits at most `remote_link_timeout_ms` for the link to
/// take a byte
/// ([`FrameReader::set_idle_timeout`], [`FrameWriter::set_idle_timeout`]).
/// A read or a write that waits longer fails with a timeout.
///
/// `is_superseded` is read once, before the `Commit`: `true` ends the join, and
/// the session attaches nothing.
///
/// # Errors
/// [`DialError::Unreachable`] when `is_superseded` was `true`, and when a frame
/// of the join could not be written or read. After the `Commit` starts to be written, it carries
/// [`CliError::CommittedRequestUnanswered`]: the session may still attach the
/// client. So does a failed write of `AttachAnswerReceived`, after which the
/// session holds the client. [`DialError::Restarting`] when the serving
/// router refused the join with [`koshi_ipc::router::ROUTER_RESTARTING_MESSAGE`], and carrying
/// [`CliError::SessionRestarting`] when the session refused the `Prepare` or
/// the `Commit` while it replaces its process image. [`DialError::Refused`]
/// when the server answered and every identical join after it gets the same
/// answer: the admitted secret does not reach `session_selector`, that session
/// does not answer, the session protocol versions do not overlap, or its
/// answer is a frame this attach cannot read. An answer to the `Commit` of another kind carries
/// [`CliError::CommittedRequestUnanswered`].
#[allow(clippy::too_many_arguments)]
fn join_remote_session(
    remote_link: RemoteLink,
    server_label: &str,
    connection_token: ConnectionToken,
    session_selector: &SessionSelector,
    resume_client_id: Option<ClientId>,
    resume_token: Option<&ConnectionToken>,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    placement_preview_target: Option<PanePlacementPreviewTarget>,
    painted_input_view: Option<PaintedInputView>,
    is_viewer_local_input_mode_on: bool,
    viewer_consent: ViewerConsent,
    remote_link_timeout_ms: u32,
    is_superseded: &AtomicBool,
    dial_stop: Option<&TransferStop>,
) -> Result<JoinedSession, DialError> {
    let link_timeout = Duration::from_millis(u64::from(remote_link_timeout_ms));
    let local_address = remote_link.local_address;
    let (mut reader, mut writer) =
        remote_client::attach_remote_session(remote_link, session_selector.clone(), link_timeout)
            .map_err(DialError::Unreachable)?;
    writer
        .send(&build_attach_prepare_request(
            resume_client_id,
            resume_token,
            attach_settings,
            cell_size,
            Some(remote_link_timeout_ms),
            placement_preview_target,
            painted_input_view,
            is_viewer_local_input_mode_on,
            viewer_consent,
        ))
        .map_err(build_link_failure)?;
    let forwarded_hello_answer =
        remote_client::read_forwarded_hello_answer(&mut reader, server_label, session_selector)?;
    talk::parse_session_hello_answer(forwarded_hello_answer.hello_response)
        .map_err(DialError::Refused)?;
    let ping_interval = compute_heartbeat_interval(remote_link_timeout_ms);
    let prepare_response = read_answer_while_pinging(&mut reader, &mut writer, ping_interval)
        .map_err(build_link_failure)?;
    validate_attach_prepare_answer(prepare_response)?;
    if is_superseded.load(Ordering::SeqCst) {
        return Err(DialError::Unreachable(CliError::Runtime {
            detail: String::from("a newer dial took the place of this one"),
        }));
    }
    let commit_deadline = Instant::now() + remote_client::JOIN_TIMEOUT_DURATION;
    reader.set_deadline(Some(commit_deadline));
    writer.set_deadline(Some(commit_deadline));
    let commit_request = IpcRequest {
        request_id: 3,
        request_kind: IpcRequestKind::Commit,
    };
    writer
        .send(&commit_request)
        .map_err(build_committed_attach_failure)?;
    let attach_response = read_answer_while_pinging(&mut reader, &mut writer, ping_interval)
        .map_err(build_committed_attach_failure)?;
    let attach_result = match attach_response.answer_result {
        MaybeKnown::Known(attach_result) => attach_result,
        MaybeKnown::Unknown { variant_name } => {
            return Err(DialError::Refused(CliError::CommittedRequestUnanswered {
                detail: talk::SESSION_PEER_WORDS.format_unexpected_reply_detail(&variant_name),
            }))
        }
    };
    let attach_answer =
        parse_attached_session(attach_result).map_err(DialError::from_session_refusal)?;
    if let Some(dial_stop) = dial_stop {
        dial_stop.keep_attempt_connection();
    }
    writer
        .send(&build_attach_answer_received_request())
        .map_err(build_committed_attach_failure)?;

    // Joined: the join's deadline is taken away, and each socket read and
    // write waits at most the link timeout for a byte.
    reader.set_deadline(None);
    writer.set_deadline(None);
    reader.set_idle_timeout(Some(link_timeout));
    writer.set_idle_timeout(Some(link_timeout));
    Ok(JoinedSession {
        reader,
        writer,
        connection_token,
        attach_answer,
        attach_answered_at: MachineUptime::read(),
        transfer_ticket: forwarded_hello_answer.transfer_ticket,
        attach_viewer_consent: viewer_consent,
        local_address: Some(local_address),
        server_access: None,
    })
}

/// The [`DialError`] a failed read or write on an open link to a server, or on
/// an open connection to a session, maps to. It carries what
/// [`talk::build_ipc_unavailable_error`] gives: [`DialError::Refused`] for
/// [`CliError::PreviousReleaseServer`], a server that koshi 0.1.0 to 0.4.0
/// started, and [`DialError::Unreachable`] for every other failure.
fn build_link_failure(ipc_error: IpcError) -> DialError {
    match talk::build_ipc_unavailable_error(ipc_error) {
        previous_release_refusal @ CliError::PreviousReleaseServer { .. } => {
            DialError::Refused(previous_release_refusal)
        }
        link_failure => DialError::Unreachable(link_failure),
    }
}

/// The [`DialError::Unreachable`] for `ipc_error`, a failed write of this
/// client's `Commit` or a failed read of its answer: it carries what
/// [`talk::build_committed_request_unanswered_error`] gives. The session may
/// still attach the client it holds.
fn build_committed_attach_failure(ipc_error: IpcError) -> DialError {
    DialError::Unreachable(talk::build_committed_request_unanswered_error(ipc_error))
}

/// Read the next answer on `reader`, and write a `Ping`, numbered 2, on
/// `writer` every `ping_interval` until the answer is read. A `Ping` that
/// cannot be written ends the pings, and the read goes on.
///
/// Example: an interval of 1 second and an answer read after 2.5 seconds
/// write two `Ping` requests, at 1 and 2 seconds.
///
/// # Errors
/// The failure of the read.
fn read_answer_while_pinging(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    ping_interval: Duration,
) -> Result<IncomingResponse, IpcError> {
    thread::scope(|join_scope| {
        // Dropped once the answer is read, which ends the pings.
        let (answer_read_sender, answer_read_receiver) = mpsc::channel::<()>();
        thread::Builder::new()
            .name("koshi-join-pinger".to_string())
            .spawn_scoped(join_scope, move || {
                while answer_read_receiver.recv_timeout(ping_interval)
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let join_ping = IpcRequest {
                        request_id: 2,
                        request_kind: IpcRequestKind::Ping,
                    };
                    if writer.send(&join_ping).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn join ping thread");
        let incoming_response = reader.recv_answer();
        drop(answer_read_sender);
        incoming_response
    })
}

/// `Ok` when `prepare_response` is the session's `Prepared` answer to the
/// `Prepare` carrying this client's Attach.
///
/// # Errors
/// What [`DialError::from_session_refusal`] gives for what
/// [`talk::build_peer_refusal_error`] gives for a refusal, and
/// [`DialError::Refused`] carrying the unexpected reply for every other answer.
fn validate_attach_prepare_answer(prepare_response: IncomingResponse) -> Result<(), DialError> {
    let prepare_result = talk::SESSION_PEER_WORDS
        .take_response_result(prepare_response)
        .map_err(DialError::Refused)?;
    match prepare_result {
        IpcResult::Prepared => Ok(()),
        IpcResult::Error(refusal) => Err(DialError::from_session_refusal(
            talk::build_peer_refusal_error(&refusal),
        )),
        unexpected_result => Err(DialError::Refused(
            talk::SESSION_PEER_WORDS.build_unexpected_reply_error(&unexpected_result),
        )),
    }
}

/// Come back into `session_id` after it said it is replacing its own process
/// image, and hand back the connection this viewer came back on.
///
/// On this machine [`rejoin_session`] waits for the session's new socket, and
/// the returned [`JoinedSession`] carries the token that socket was advertised
/// under. For a session on another machine the whole dial runs again — no
/// endpoint file for that session exists on this machine — through
/// [`redial_restarted_remote_session_with`], until the serving machine reaches
/// the restarted session, the restarted session refuses this build's protocol
/// version, or [`RESTART_WINDOW_DURATION`] passes. Each dial waits
/// [`REMOTE_RESTART_POLL_INTERVAL_DURATION`] before it starts, the first dial
/// included.
///
/// `connection_token` is the token the connection that ended was opened
/// under; on this machine the wait watches the endpoint file for another one.
/// `remote_link_timeout_ms` goes to [`dial_remote`] for a session on a server.
/// The returned resume token is the secret the attach this client came back
/// on minted.
///
/// The Attach names `client_id` and presents `resume_token`, the secret the
/// attach of the connection that ended minted, as the proof of that claim. It
/// carries `placement_preview_target`, the placement target the client
/// previews, `painted_input_view`, the input fields of the newest frame the
/// client painted, and `is_viewer_local_input_mode_on`, whether the client
/// keeps its keys in a local input mode. A session that still holds that
/// record hands it back with its view. The returned client is `client_id` when the session handed
/// its record back, and a fresh client the session minted when it cannot: a
/// restart that could not bring the carried layout back holds no record, a
/// record whose tab closed is not handed back, a record an earlier attach
/// already claimed is not handed back again, and a claim with no token or
/// another token is not proven. Example: a record whose tab closed is taken over by its token,
/// and the fresh client comes back with that record's view on the first tab.
///
/// `is_superseded` says that a newer attempt took the place of this one. On a
/// server, the join it reads `true` in ends before its `Commit`.
///
/// `Err` carries the ending the attachment reports: what [`rejoin_session`]
/// answers on this machine, and what [`redial_restarted_remote_session_with`]
/// answers on a server.
///
/// On this machine the router's token is read from its endpoint file before the
/// rejoin starts. A rejoin that ends as
/// [`AttachmentEnding::RestartedIntoIncompatibleBuild`] returns only after
/// [`wait_for_router_restart`](router_client::wait_for_router_restart) sees another token, or after
/// [`RESTART_WINDOW_DURATION`] passes with no `koshi update` holding the update
/// lock, or once `is_superseded` is `true`. No router endpoint file means no
/// wait.
#[allow(clippy::too_many_arguments)]
fn reconnect_after_restart(
    home: &Home,
    session_id: SessionId,
    client_id: ClientId,
    connection_token: &ConnectionToken,
    resume_token: Option<&ConnectionToken>,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    placement_preview_target: Option<PanePlacementPreviewTarget>,
    painted_input_view: Option<PaintedInputView>,
    is_viewer_local_input_mode_on: bool,
    remote_servers: &[RemoteServerConfig],
    should_show_system_notifications: bool,
    remote_link_timeout_ms: u32,
    is_superseded: &AtomicBool,
) -> Result<JoinedSession, AttachmentEnding> {
    let restart_deadline = Instant::now() + RESTART_WINDOW_DURATION;
    match home {
        Home::Local {
            runtime_directory, ..
        } => {
            let router_endpoint_path = resolve_router_endpoint_path(runtime_directory);
            let router_connection_token_before_restart =
                EndpointFile::load_from_path(&router_endpoint_path)
                    .ok()
                    .map(|router_endpoint| router_endpoint.connection_token);
            let rejoin_result = rejoin_session(
                runtime_directory,
                session_id,
                client_id,
                connection_token,
                resume_token,
                restart_deadline,
                attach_settings,
                cell_size,
                placement_preview_target,
                painted_input_view,
                is_viewer_local_input_mode_on,
                should_show_system_notifications,
            );
            if rejoin_result.as_ref().is_err_and(|rejoin_ending| {
                matches!(
                    rejoin_ending,
                    AttachmentEnding::RestartedIntoIncompatibleBuild { .. }
                )
            }) {
                if let Some(router_connection_token_before_restart) =
                    &router_connection_token_before_restart
                {
                    let has_router_restarted = router_client::wait_for_router_restart(
                        runtime_directory,
                        router_connection_token_before_restart,
                        Instant::now() + RESTART_WINDOW_DURATION,
                        Some(is_superseded),
                    );
                    if !has_router_restarted {
                        tracing::warn!(
                            "the router did not restart inside the restart window; \
                             attaching again through the router as it is"
                        );
                    }
                }
            }
            rejoin_result
        }
        Home::Remote {
            saved_server_handle,
        } => redial_restarted_remote_session_with(
            || {
                dial_remote(
                    saved_server_handle,
                    &SessionSelector::SessionId(session_id),
                    Some(client_id),
                    resume_token,
                    attach_settings,
                    cell_size,
                    placement_preview_target,
                    painted_input_view,
                    is_viewer_local_input_mode_on,
                    remote_servers,
                    should_show_system_notifications,
                    remote_link_timeout_ms,
                    is_superseded,
                    None,
                    None,
                    None,
                )
            },
            restart_deadline,
            client_id,
            resume_token,
        ),
    }
}

/// Dial a session on a server again with `dial_connection` after it said it
/// is replacing its own process image, and hand back the session it joined.
///
/// The pause of [`REMOTE_RESTART_POLL_INTERVAL_DURATION`] comes before each
/// dial. A dial that fails is dialed again until `restart_deadline` passes.
/// After a [`CliError::OutdatedServer`] refusal the pause doubles with each
/// such refusal in a row, to at most [`MAX_UNATTENDED_REDIAL_WAIT_DURATION`]:
/// 250 ms, 500 ms, 1 s, 2 s, 4 s, then 8 s. A [`DialError::Refused`] that names
/// the build of this koshi ([`is_build_refusal`]), or that did not admit the
/// secret ([`CliError::AccessRefused`]), ends the dialing at once.
///
/// # Errors
/// [`AttachmentEnding::RemoteRefusedThisBuild`] carrying that refusal and the
/// claim on `client_id` and `resume_token`, at once.
/// [`AttachmentEnding::RefusedAfterRestart`] carrying
/// [`CliError::AccessRefused`], at once. After the first failed dial
/// that ends past `restart_deadline`: [`AttachmentEnding::RefusedAfterRestart`] carrying that
/// dial's refusal when it is a [`DialError::Refused`], and
/// [`AttachmentEnding::Restarting`] when it is a [`DialError::Unreachable`] or a
/// [`DialError::Restarting`].
fn redial_restarted_remote_session_with(
    mut dial_connection: impl FnMut() -> Result<JoinedSession, DialError>,
    restart_deadline: Instant,
    client_id: ClientId,
    resume_token: Option<&ConnectionToken>,
) -> Result<JoinedSession, AttachmentEnding> {
    let mut retry_wait = REMOTE_RESTART_POLL_INTERVAL_DURATION;
    loop {
        thread::sleep(retry_wait);
        let redial_error = match dial_connection() {
            Ok(joined_session) => return Ok(joined_session),
            Err(DialError::Refused(build_refusal)) if is_build_refusal(&build_refusal) => {
                tracing::warn!(%build_refusal, "the server refused this koshi build");
                return Err(AttachmentEnding::RemoteRefusedThisBuild {
                    refusal: Box::new(build_refusal),
                    rejoin_claim: build_rejoin_claim(client_id, resume_token),
                });
            }
            Err(DialError::Refused(access_refusal @ CliError::AccessRefused { .. })) => {
                tracing::warn!(%access_refusal, "the restarted session refused this client");
                return Err(AttachmentEnding::RefusedAfterRestart(Box::new(
                    access_refusal,
                )));
            }
            Err(redial_error) => redial_error,
        };
        if Instant::now() < restart_deadline {
            retry_wait = match &redial_error {
                DialError::Refused(CliError::OutdatedServer { .. }) => {
                    (retry_wait * 2).min(MAX_UNATTENDED_REDIAL_WAIT_DURATION)
                }
                _ => REMOTE_RESTART_POLL_INTERVAL_DURATION,
            };
            continue;
        }
        return Err(match redial_error {
            DialError::Refused(redial_refusal) => {
                tracing::warn!(%redial_refusal, "the restarted session refused this client");
                AttachmentEnding::RefusedAfterRestart(Box::new(redial_refusal))
            }
            DialError::Unreachable(redial_failure) | DialError::Restarting(redial_failure) => {
                tracing::warn!(%redial_failure, "could not reach the restarted session");
                AttachmentEnding::Restarting
            }
        });
    }
}

/// Whether `refusal` holds for this koshi build and may not hold for another one:
/// this koshi is too old ([`CliError::OutdatedKoshi`]), or the session speaks
/// none of its protocol versions ([`CliError::ProtocolVersionRefused`]).
fn is_build_refusal(refusal: &CliError) -> bool {
    matches!(
        refusal,
        CliError::OutdatedKoshi { .. } | CliError::ProtocolVersionRefused { .. }
    )
}

/// The claim that asks a session for `client_id` back with `resume_token`, or
/// `None` with no token.
fn build_rejoin_claim(
    client_id: ClientId,
    resume_token: Option<&ConnectionToken>,
) -> Option<RejoinClaim> {
    resume_token.map(|resume_token| RejoinClaim {
        client_id,
        resume_token: resume_token.clone(),
    })
}

/// When a viewer whose link dropped dials its server again, and what its tag
/// reads at each moment. `koshi download --remote` and
/// `koshi upload --remote` dial again on the same schedule.
///
/// The first dial goes out 1 second after the link dropped, and each failed
/// dial doubles the pause before the next: 1 second, 2, 4, 8, 16, 32, then 60,
/// or the maximum that
/// [`with_maximum_retry_wait`](Self::with_maximum_retry_wait) sets. The
/// schedule has no end.
/// The countdown is read from the next dial's deadline at each moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedialSchedule {
    /// The dial that runs or comes next, counting from 1.
    attempt: u32,
    /// The pause taken before the dial `attempt` names.
    retry_wait: Duration,
    /// The longest pause.
    maximum_retry_wait: Duration,
    /// When the dial `attempt` names goes out, or `None` while it runs.
    next_dial_at: Option<Instant>,
    /// When the last dial went out, or `None` before the first.
    last_dial_started_at: Option<Instant>,
}

impl RedialSchedule {
    /// The schedule of a link that dropped at `link_dropped_at`: attempt 1,
    /// going out 1 second after the drop, and pauses of at most 60 seconds.
    pub fn from_link_drop_at(link_dropped_at: Instant) -> Self {
        RedialSchedule {
            attempt: 1,
            retry_wait: FIRST_REDIAL_WAIT_DURATION,
            maximum_retry_wait: MAX_REDIAL_WAIT_DURATION,
            next_dial_at: Some(link_dropped_at + FIRST_REDIAL_WAIT_DURATION),
            last_dial_started_at: None,
        }
    }

    /// This schedule with pauses of at most `maximum_retry_wait`.
    #[must_use]
    pub fn with_maximum_retry_wait(mut self, maximum_retry_wait: Duration) -> Self {
        self.maximum_retry_wait = maximum_retry_wait;
        self
    }

    /// When the next dial goes out, or `None` while a dial runs.
    #[must_use]
    pub fn get_next_dial_at(&self) -> Option<Instant> {
        self.next_dial_at
    }

    /// The tag state at `current_time`: the attempt, and the whole seconds left
    /// before it goes out, rounded up, or `None` while it runs. 2.3 seconds
    /// left reads `retry in 3s`, and 2 seconds left reads `retry in 2s`.
    fn build_reconnecting(&self, current_time: Instant) -> Reconnecting {
        Reconnecting {
            attempt: self.attempt,
            retry_in_seconds: self.next_dial_at.map(|next_dial_at| {
                let remaining_duration = next_dial_at.saturating_duration_since(current_time);
                let whole_second_count =
                    remaining_duration.as_secs() + u64::from(remaining_duration.subsec_nanos() > 0);
                u32::try_from(whole_second_count).unwrap_or(u32::MAX)
            }),
        }
    }

    /// How long after `current_time` the tag reads another number of seconds
    /// or the next dial is due, whichever comes first. `None` while a dial
    /// runs. 2.3 seconds left wakes after 0.3 seconds, and 2 seconds left
    /// wakes after 1 second.
    pub fn compute_next_wakeup(&self, current_time: Instant) -> Option<Duration> {
        let remaining_duration = self.next_dial_at?.saturating_duration_since(current_time);
        let fractional_second = Duration::from_nanos(u64::from(remaining_duration.subsec_nanos()));
        if fractional_second.is_zero() {
            Some(remaining_duration.min(Duration::from_secs(1)))
        } else {
            Some(fractional_second)
        }
    }

    /// Mark the dial due at `current_time` as running and return `true`.
    /// Returns `false`, changing nothing, while a dial runs or before the next
    /// one is due.
    pub fn start_due_dial(&mut self, current_time: Instant) -> bool {
        let is_dial_due = self
            .next_dial_at
            .is_some_and(|next_dial_at| next_dial_at <= current_time);
        if is_dial_due {
            self.next_dial_at = None;
            self.last_dial_started_at = Some(current_time);
        }
        is_dial_due
    }

    /// Sleep until the next dial is due, then mark it as running. Returns at once
    /// while a dial runs.
    pub fn wait_for_next_dial(&mut self) {
        if let Some(next_dial_at) = self.next_dial_at {
            thread::sleep(next_dial_at.saturating_duration_since(Instant::now()));
            self.start_due_dial(Instant::now());
        }
    }

    /// Schedule the next dial after the running one failed at
    /// `dial_failed_at`: the pause doubles, up to the longest one, and the
    /// attempt counts up. Changes nothing when the next dial is scheduled
    /// already.
    pub fn schedule_next_dial(&mut self, dial_failed_at: Instant) {
        if self.next_dial_at.is_some() {
            return;
        }
        self.retry_wait = (self.retry_wait * 2).min(self.maximum_retry_wait);
        self.attempt += 1;
        self.next_dial_at = Some(dial_failed_at + self.retry_wait);
    }

    /// Schedule a dial at `current_time`, or 1 second after the last dial went
    /// out when that is later. The pauses start again from 1 second. While a
    /// dial runs, the new dial is the attempt after it.
    fn dial_at_once(&mut self, current_time: Instant) {
        if self.next_dial_at.is_none() {
            self.attempt += 1;
        }
        self.retry_wait = FIRST_REDIAL_WAIT_DURATION;
        self.next_dial_at = Some(match self.last_dial_started_at {
            Some(last_dial_started_at) => {
                current_time.max(last_dial_started_at + MIN_DIAL_START_INTERVAL_DURATION)
            }
            None => current_time,
        });
    }

    /// Schedule a dial as [`dial_at_once`](Self::dial_at_once) does for a key
    /// that a person pressed. Changes nothing while a dial runs.
    fn dial_for_key_press(&mut self, current_time: Instant) {
        if self.next_dial_at.is_some() {
            self.dial_at_once(current_time);
        }
    }
}

/// Runs one attempt to get the link back. The flag says that a newer attempt
/// took its place: an attempt that reads it set joins nothing.
type AttemptRejoin = Arc<dyn Fn(&AtomicBool) -> RejoinAnswer + Send + Sync>;

/// How the loop gets a link back after the one it held ended.
#[derive(Debug)]
enum LinkRecovery {
    /// A remote viewer dials its server again on this schedule.
    Redial(RedialSchedule),
    /// The viewer joins its restarted session again.
    RestartRejoin,
}

/// Hold `held_input` in `input_hold_slot`, after the inputs already there, and
/// return the inputs that this drops, oldest first: none when the hold takes
/// it. An input past the limits of [`InputHold`] drops everything held and
/// itself, and leaves `None` in the slot. A slot that holds `None` drops every
/// input.
fn hold_input_in(input_hold_slot: &mut Option<InputHold>, held_input: HeldInput) -> Vec<HeldInput> {
    let Some(input_hold) = input_hold_slot else {
        return vec![held_input];
    };
    let Err(refused_input) = input_hold.hold_input(held_input) else {
        return Vec::new();
    };
    tracing::warn!("more input arrived than this client holds; everything held is dropped");
    let mut dropped_inputs = take(&mut input_hold.held_inputs);
    dropped_inputs.push(refused_input);
    *input_hold_slot = None;
    dropped_inputs
}

/// Put back the lock mode and the pending lock command that `client` had
/// before the first [`HeldInput::LockCommand`] of `dropped_inputs` switched
/// it. Changes nothing when `dropped_inputs` holds no lock command.
fn roll_back_held_lock_commands(client: &mut Client, dropped_inputs: &[HeldInput]) {
    let Some((lock_mode, pending_lock_command_id)) =
        dropped_inputs
            .iter()
            .find_map(|dropped_input| match dropped_input {
                HeldInput::LockCommand {
                    lock_state_before_command,
                    ..
                } => Some(*lock_state_before_command),
                HeldInput::Keyboard { .. }
                | HeldInput::FiredBinding { .. }
                | HeldInput::Paste { .. } => None,
            })
    else {
        return;
    };
    client.set_lock_mode(lock_mode);
    client.set_pending_lock_command_id(pending_lock_command_id);
}

/// The keys, fired bindings and pastes that the time with no link or a paste
/// upload holds, in the order they were typed.
#[derive(Debug, Default)]
struct InputHold {
    /// The held input, oldest first.
    held_inputs: Vec<HeldInput>,
    /// The time each input of `held_inputs` was held, on this machine's uptime
    /// clock, in the same order.
    typed_times: Vec<Option<MachineUptime>>,
    /// The keys, fired bindings and pastes that count toward
    /// [`MAX_HELD_INPUT_COUNT`]: the ones in `held_inputs`, where a
    /// [`HeldInput::Keyboard`] counts each of its keys, and the ones that
    /// [`with_input_count`](Self::with_input_count) started with.
    held_input_count: usize,
    /// The bytes of paste text in `held_inputs`. At most
    /// [`MAX_FRAME_BYTE_COUNT`].
    held_paste_byte_count: usize,
}

impl InputHold {
    /// An empty hold in which `input_count` keys, fired bindings and pastes
    /// count already.
    fn with_input_count(input_count: usize) -> Self {
        InputHold {
            held_input_count: input_count,
            ..InputHold::default()
        }
    }

    /// Add `held_input` after the inputs already held. Gives `held_input` back,
    /// holding nothing more, when the hold would then carry more than
    /// [`MAX_HELD_INPUT_COUNT`] keys, fired bindings and pastes, or more than
    /// [`MAX_FRAME_BYTE_COUNT`] bytes of paste text. A [`HeldInput::Keyboard`]
    /// of 2 keys added to 1023 held inputs is refused.
    fn hold_input(&mut self, held_input: HeldInput) -> Result<(), HeldInput> {
        let (added_input_count, paste_byte_count) = match &held_input {
            HeldInput::Keyboard { key_inputs, .. } => (key_inputs.len(), 0),
            HeldInput::Paste { pasted_text, .. } => (1, pasted_text.len()),
            HeldInput::FiredBinding { .. } | HeldInput::LockCommand { .. } => (1, 0),
        };
        let held_input_count = self.held_input_count.saturating_add(added_input_count);
        let held_paste_byte_count = self.held_paste_byte_count.saturating_add(paste_byte_count);
        if held_input_count > MAX_HELD_INPUT_COUNT
            || held_paste_byte_count > MAX_FRAME_BYTE_COUNT as usize
        {
            return Err(held_input);
        }
        self.held_input_count = held_input_count;
        self.held_paste_byte_count = held_paste_byte_count;
        self.held_inputs.push(held_input);
        self.typed_times.push(MachineUptime::read());
        Ok(())
    }
}

/// One held input, in the form it goes up once it is released. Each one carries the move count of the frame on the screen when its
/// read happened.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HeldInput {
    /// The keys of one read the base keymap passed through, and the key
    /// releases, oldest first. Sent as one [`IpcRequestKind::Keyboard`].
    Keyboard {
        /// The keys, oldest first.
        key_inputs: Vec<KeyInput>,
        /// The move count of the frame on the screen when the keys were read.
        painted_input_pane_moved_by_others_count: u64,
    },
    /// A binding the base keymap fired, other than the quit binding and a
    /// lock binding. Run as [`Uplink::run_dispatch_plan`] runs it.
    FiredBinding {
        /// The binding's plan.
        dispatch_plan: DispatchPlan,
        /// The action the binding fired, with its move count.
        fired_action: FiredAction,
    },
    /// A lock binding the base keymap fired. Sent as the `SetLockMode` command
    /// for `lock_mode` under `lock_command_id`, naming `fired_action`.
    LockCommand {
        /// The command id the viewer waits for, minted when the binding fired.
        lock_command_id: CommandId,
        /// The lock mode the binding set on the viewer when it fired.
        lock_mode: LockMode,
        /// The action the binding fired, with its move count.
        fired_action: FiredAction,
        /// The viewer's lock mode and pending lock command id from before the
        /// binding set `lock_mode`, which a drop of this input puts back.
        lock_state_before_command: (LockMode, Option<CommandId>),
    },
    /// Pasted text. Sent as [`IpcRequestKind::Paste`].
    Paste {
        /// The pasted text, exactly as the outer terminal delivered it.
        pasted_text: String,
        /// The move count of the frame on the screen when the paste was read.
        painted_input_pane_moved_by_others_count: u64,
    },
}

/// Run the stretch with no link: read this terminal, keep the tag on the
/// screen, run the attempts to get the link back, and hand back the session
/// one of them joined.
///
/// `leftover_events` are read first, in order, then the loop's channel. Each
/// attempt runs `attempt_rejoin` on its own thread through
/// [`spawn_rejoin_attempt`], and its answer arrives on the channel. A restart
/// rejoin starts one attempt at once. A redial starts one each time its
/// [`RedialSchedule`] says a dial is due, and draws
/// `RECONNECTING (attempt 2, retry in 2s)`, then
/// `RECONNECTING (attempt 2, dialing)` while the dial runs. A key press, a
/// change that `network_watch` reports, and a sleep of this machine make the next
/// dial due at once. An attempt that starts while another runs takes its place:
/// only a join of the older one still counts. A dial that meets another
/// certificate is dialed again, and the first one posts a notification.
///
/// `attempt_redial` is the attempt of a redial, or `None` when `attempt_rejoin`
/// is one. A restart rejoin that cannot reach the machine becomes a redial with
/// it, and ends with `None`. Each read waits
/// until the earliest of: the next tag change or due dial, the open key
/// sequence's ambiguity deadline, and the screen's image or animation wakeup.
///
/// Keys resolve against the base keymap, never the pane placement keymap; under
/// a prompt card, the keys the card's keymap binds resolve there. A paste
/// upload keeps running: its worker events and its deadlines are handled, the
/// card's actions run at once ([`is_run_while_input_is_held`]), and every other
/// key, binding and paste goes to its hold while it holds input
/// ([`Uplink::hold_upload_input`]). The
/// quit binding, including one an ambiguity deadline fires, returns
/// [`AttachmentEnding::LeftWhileReconnecting`] at once. A join that is still on
/// the channel then sends `Leaving { is_returning: true }` when the channel is
/// dropped, as [`JoinedSessionGuard`] states. Every other key and paste is held
/// for the next link ([`Uplink::hold_offline_input`]), and [`hold_fired_binding`]
/// says what a binding does. The keys of one read
/// that go to the pane are held as one [`HeldInput::Keyboard`], which ends at
/// any event or key outcome that is not such a key; a key that opens a
/// sequence keeps its breadcrumb. A held lock binding switches the lock mode
/// the next key resolves in: `<C-l>` then `<C-l>` holds `SetLockMode` for
/// `Locked`, then for `Normal`. Each input event is judged at the instant the
/// input thread read it: an open sequence whose ambiguity deadline passed
/// before then fires before the event is handled, and no deadline is judged at
/// the clock while an event the input thread read is still on its way. Example:
/// `<C-y>` binds `core:new-tab` and opens `<C-y> a`, and a paste is read 600 ms
/// after `<C-y>` with a 500 ms chord timeout: the held `NewTab` comes before
/// the held paste. A frame from the connection that ended is dropped. A resize
/// is dropped and not recorded. A mouse event goes to the prompt card
/// against `last_mouse_frame`, the frame this terminal last painted
/// ([`Client::handle_prompt_card_mouse`]): a left click on `[Stop]` stops
/// the upload, as it does while the link is up. Every other mouse event is
/// dropped and not recorded. A cell-size reply is taken
/// by `cell_size_query` and not sent. A terminal focus report goes to
/// [`Client::handle_outer_terminal_focus_change`], the same as while the link
/// is up, and is not sent: the next connection sends the last report.
/// `client`'s link status follows the stretch and is [`LinkStatus::Linked`]
/// again when this returns. A restart rejoin draws the screen once more with
/// no link tag. A redial that joins draws it with `RECONNECTED`, which stays
/// for [`RECONNECTED_TAG_DURATION`](crate::RECONNECTED_TAG_DURATION)
/// ([`Client::show_reconnected_tag`]).
///
/// # Errors
/// [`AttachmentEnding::TerminalGone`] when this terminal hangs up.
/// [`AttachmentEnding::LeftWhileReconnecting`] for the quit binding. The ending
/// an attempt answered with [`RejoinAnswer::Ended`].
/// [`AttachmentEnding::Restarting`] for a restart rejoin that cannot reach the
/// session, with no `attempt_redial`.
#[allow(clippy::too_many_arguments)]
fn run_without_link<B: Backend, W: Write>(
    home: &Home,
    mut link_recovery: LinkRecovery,
    leftover_events: Vec<Incoming>,
    attempt_rejoin: &AttemptRejoin,
    attempt_redial: Option<&AttemptRejoin>,
    network_watch: Option<&NetworkWatch>,
    client: &mut Client,
    screen: &mut Screen<B>,
    last_mouse_frame: Option<&MouseFrame>,
    uplink: &mut Uplink,
    terminal_writer: &mut W,
    cell_size_query: &mut terminal::CellSizeQuery,
    clipboard_read_requests: &mut clipboard_read_request::ClipboardReadRequests,
    clipboard_copies: &mut clipboard_copy::ClipboardCopies,
    incoming_sender: &mpsc::SyncSender<Incoming>,
    incoming_receiver: &mpsc::Receiver<Incoming>,
) -> Result<JoinedSession, AttachmentEnding> {
    let active_tab_id =
        last_mouse_frame.map(|mouse_frame| mouse_frame.client_snapshot.active_tab_id);
    // Set once a newer attempt takes the place of the newest one, or once the
    // stretch ends.
    let mut is_newest_attempt_superseded = Arc::new(AtomicBool::new(false));
    if let LinkRecovery::RestartRejoin = link_recovery {
        is_newest_attempt_superseded =
            spawn_rejoin_attempt(Arc::clone(attempt_rejoin), incoming_sender.clone());
    }
    let mut has_network_changed = false;
    let mut is_other_certificate_posted = false;
    let mut leftover_events = leftover_events.into_iter();
    let rejoin_result = 'stretch: loop {
        let current_time = Instant::now();
        if network_watch.is_some_and(NetworkWatch::take_network_change) {
            has_network_changed = true;
        }
        if take(&mut has_network_changed) {
            if let LinkRecovery::Redial(redial_schedule) = &mut link_recovery {
                redial_schedule.dial_at_once(current_time);
            }
        }
        let link_status = match &mut link_recovery {
            LinkRecovery::Redial(redial_schedule) => {
                if redial_schedule.start_due_dial(current_time) {
                    is_newest_attempt_superseded.store(true, Ordering::SeqCst);
                    is_newest_attempt_superseded = spawn_rejoin_attempt(
                        Arc::clone(attempt_redial.unwrap_or(attempt_rejoin)),
                        incoming_sender.clone(),
                    );
                }
                LinkStatus::Redialing(redial_schedule.build_reconnecting(current_time))
            }
            LinkRecovery::RestartRejoin => LinkStatus::AwaitingRestartedSession,
        };
        client.set_link_status(link_status);
        uplink.session_mover.send_waiting_marker();
        uplink.expire_paste_upload_timers(client, current_time);
        uplink.post_due_access_end_warning(client);
        let input_judge_time = client.get_input_read_clock().find_input_judge_time();
        if let Some(fired_action) = input_judge_time
            .and_then(|input_judge_time| client.expire_key_sequence(input_judge_time))
        {
            if hold_fired_binding(client, uplink, fired_action).is_break() {
                break Err(AttachmentEnding::LeftWhileReconnecting);
            }
        }
        screen.refresh(client, active_tab_id);
        write_host_reply_bytes(uplink, terminal_writer);
        let incoming_event = match leftover_events.next() {
            Some(leftover_event) => leftover_event,
            None => {
                let wakeup_computed_at = Instant::now();
                let tag_wakeup_duration = match &link_recovery {
                    LinkRecovery::Redial(redial_schedule) => {
                        redial_schedule.compute_next_wakeup(wakeup_computed_at)
                    }
                    LinkRecovery::RestartRejoin => None,
                };
                let next_wakeup_duration = select_earliest_duration(
                    select_earliest_duration(
                        select_earliest_duration(
                            tag_wakeup_duration,
                            client.compute_next_key_wakeup(wakeup_computed_at),
                        ),
                        select_earliest_duration(
                            uplink.paste_upload.compute_next_wakeup(wakeup_computed_at),
                            uplink.access_end_watch.compute_next_wakeup(),
                        ),
                    ),
                    select_earliest_duration(
                        select_earliest_duration(
                            screen.compute_next_image_wakeup_at(wakeup_computed_at),
                            client.compute_next_notification_wakeup(wakeup_computed_at),
                        ),
                        screen.compute_next_placement_animation_wakeup_at(
                            wakeup_computed_at,
                            compute_frame_interval(
                                client.get_client_config().max_frames_per_second,
                            ),
                        ),
                    ),
                );
                let sleep_clock = MachineSleepClock::start(next_wakeup_duration);
                let receive_result = match next_wakeup_duration {
                    Some(wakeup_duration) => incoming_receiver.recv_timeout(wakeup_duration),
                    None => incoming_receiver
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                has_network_changed = sleep_clock.find_sleep_duration().is_some();
                match receive_result {
                    Ok(incoming_event) => incoming_event,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break Err(AttachmentEnding::ConnectionDied)
                    }
                }
            }
        };
        match incoming_event {
            // A frame read from the connection that ended.
            Incoming::Frame { .. }
            | Incoming::Painted { .. }
            | Incoming::ImageChunk { .. }
            | Incoming::ViewerSocketFrame { .. }
            | Incoming::ViewerSocketLocalBytes { .. }
            | Incoming::ViewerSocketLocalEnded { .. }
            | Incoming::ViewerSocketLocalWriterFinished { .. }
            | Incoming::ViewerSocketLocalConnectFinished { .. } => {}
            Incoming::ClipboardReadFinished {
                connection_index,
                clipboard_read_request_id,
                outcome,
            } => {
                clipboard_read_requests.handle_clipboard_read_finished(
                    uplink,
                    client,
                    connection_index,
                    clipboard_read_request_id,
                    outcome,
                    Instant::now(),
                );
            }
            Incoming::HostClipboardWriteEnded => {
                clipboard_copies.settle_host_write(terminal_writer);
            }
            Incoming::RemoteServerListSaveFinished {
                list_key,
                save_failure_detail,
            } => {
                remote_server_list_save::post_remote_server_list_save_failure(
                    client,
                    list_key,
                    save_failure_detail.as_deref(),
                );
            }
            Incoming::RemoteActionSaveFailed {
                remote_action_save_failure_detail,
            } => {
                remote_action_question::post_remote_action_save_failure(
                    client,
                    &remote_action_save_failure_detail,
                );
            }
            // The next iteration starts with the refresh that paints the result.
            Incoming::ImageOutputReady => {}
            Incoming::SessionMove(session_move_report) => {
                if let Some(mut move_ending) = uplink
                    .session_mover
                    .handle_report(client, session_move_report)
                {
                    if let AttachmentEnding::SwitchSession(moved_session) = &mut move_ending {
                        if uplink.offline_hold.is_some() {
                            moved_session.notices.push(format!(
                                "Keys typed while the link to session {} was down did not reach it. Join it again to type them.",
                                uplink.session_name
                            ));
                        }
                    }
                    break Err(move_ending);
                }
            }
            // No link stands to carry an answer to the session; a scheme
            // that could not be trusted still posts.
            Incoming::ViewerOpenFinished {
                trust_failure_detail,
                ..
            }
            | Incoming::ViewerOpenNeedsProgramConsent {
                trust_failure_detail,
                ..
            } => {
                viewer_open_request::post_trust_failure(client, trust_failure_detail.as_deref());
            }
            Incoming::ClickedOpenFinished {
                failure_text,
                trust_failure_detail,
            } => {
                viewer_open_request::post_trust_failure(client, trust_failure_detail.as_deref());
                if let Some(failure_text) = failure_text {
                    pane_link_click::post_clicked_failure(client, &failure_text);
                }
            }
            // The forwards that waited for it went with the link.
            Incoming::SshAgentProbeEnded => {}
            // The session list closed with the link.
            Incoming::SessionList { .. } => {}
            Incoming::SessionFolder(session_folder_report) => {
                uplink.handle_session_folder_report(client, *session_folder_report);
            }
            Incoming::PasteUpload(paste_upload_event) => {
                uplink.handle_paste_upload_event(client, paste_upload_event);
            }
            Incoming::DownloadAttemptEnded(ended_download_attempt) => {
                uplink.handle_ended_download_attempt(client, *ended_download_attempt);
            }
            // A pane forward answer is dropped while no link stands; a
            // notice posts.
            Incoming::ForwardWorkerReport(forward_worker_report) => {
                if let forward_worker::ForwardWorkerReport::Notice(forward_notice) =
                    *forward_worker_report
                {
                    post_forward_notice(client, &forward_notice);
                }
            }
            Incoming::ConfigFilesRead(config_files_read) => {
                viewer_config_watch::apply_config_files_read(client, *config_files_read);
                let client_config = client.get_client_config();
                uplink
                    .local_echo
                    .set_local_echo_mode(client_config.local_echo, None);
                uplink.end_forwards_without_consent(build_home_viewer_consent(
                    home,
                    find_home_saved_server(home).as_ref(),
                    client_config,
                ));
            }
            Incoming::NetworkChanged => has_network_changed = true,
            Incoming::RejoinAttemptEnded {
                rejoin_answer,
                is_superseded,
            } => match rejoin_answer {
                RejoinAnswer::Joined(joined_session_guard) => {
                    break Ok(joined_session_guard.release_joined_session())
                }
                _ if is_superseded.load(Ordering::SeqCst) => {}
                // The machine of the restarted session went out of reach.
                RejoinAnswer::Ended(AttachmentEnding::Restarting) if attempt_redial.is_some() => {
                    let restart_failed_at = Instant::now();
                    let mut redial_schedule = RedialSchedule::from_link_drop_at(restart_failed_at);
                    redial_schedule.dial_at_once(restart_failed_at);
                    link_recovery = LinkRecovery::Redial(redial_schedule);
                }
                RejoinAnswer::Ended(attachment_ending) => break Err(attachment_ending),
                RejoinAnswer::Unreachable(dial_failure) => match &mut link_recovery {
                    LinkRecovery::Redial(redial_schedule) => {
                        tracing::debug!(%dial_failure, "could not join the session again");
                        redial_schedule.schedule_next_dial(Instant::now());
                        if let CliError::ServerCertificateMismatch { detail } = &dial_failure {
                            if !is_other_certificate_posted {
                                is_other_certificate_posted = true;
                                client.post_core_notification(
                                    NotificationSeverity::Warning,
                                    &format!("{detail}. koshi dials again until you quit"),
                                    NonZeroU32::MIN,
                                    SystemTime::now(),
                                );
                            }
                        }
                    }
                    LinkRecovery::RestartRejoin => {
                        tracing::warn!(%dial_failure, "could not reach the restarted session");
                        break Err(AttachmentEnding::Restarting);
                    }
                },
            },
            Incoming::Input(terminal_input) => {
                let TerminalInput {
                    runtime_events,
                    read_stamp,
                } = *terminal_input;
                if matches!(runtime_events.as_slice(), [RuntimeEvent::Quit]) {
                    break Err(AttachmentEnding::TerminalGone);
                }
                client
                    .get_input_read_clock()
                    .note_input_taken(read_stamp.read_at);
                if let LinkRecovery::Redial(redial_schedule) = &mut link_recovery {
                    if runtime_events.iter().any(is_key_press) {
                        redial_schedule.dial_for_key_press(Instant::now());
                    }
                }
                // A sequence whose deadline passed before this read fires
                // first, and the read's events are handled after it.
                if let Some(expired_fired_action) = client.expire_key_sequence(read_stamp.read_at) {
                    if hold_fired_binding(client, uplink, expired_fired_action).is_break() {
                        break Err(AttachmentEnding::LeftWhileReconnecting);
                    }
                }
                // The keys of this read bound for the pane, held as one input
                // when an event that is not such a key comes, and at the end
                // of the read.
                let mut pane_key_inputs = Vec::new();
                for runtime_event in runtime_events {
                    if !matches!(runtime_event, RuntimeEvent::KeyInput { .. }) {
                        send_pane_key_inputs(client, uplink, &mut pane_key_inputs, read_stamp);
                    }
                    match runtime_event {
                        RuntimeEvent::KeyInput { key_input, .. } => {
                            if client.is_key_for_closed_center(read_stamp.read_at) {
                                continue;
                            }
                            if key_input.key_event_kind != KeyEventKind::Release {
                                client.close_tooltip();
                            }
                            let Some(chord) = key_input.to_binding_chord() else {
                                if key_input.key_event_kind != KeyEventKind::Release
                                    && client.close_keybinding_hint_popup()
                                {
                                    continue;
                                }
                                pane_key_inputs.push(key_input);
                                continue;
                            };
                            match client.resolve_key(chord, read_stamp) {
                                KeyOutcome::Fire(fired_action) => {
                                    send_pane_key_inputs(
                                        client,
                                        uplink,
                                        &mut pane_key_inputs,
                                        read_stamp,
                                    );
                                    if hold_fired_binding(client, uplink, fired_action).is_break() {
                                        break 'stretch Err(
                                            AttachmentEnding::LeftWhileReconnecting,
                                        );
                                    }
                                }
                                KeyOutcome::PassThrough(_) => pane_key_inputs.push(key_input),
                                KeyOutcome::Pending | KeyOutcome::Discard => {
                                    send_pane_key_inputs(
                                        client,
                                        uplink,
                                        &mut pane_key_inputs,
                                        read_stamp,
                                    );
                                }
                            }
                        }
                        RuntimeEvent::HostPaste { pasted_text, .. } => {
                            if client.close_keybinding_hint_popup() {
                                continue;
                            }
                            uplink.send_held_input(
                                client,
                                HeldInput::Paste {
                                    pasted_text,
                                    painted_input_pane_moved_by_others_count: read_stamp
                                        .painted_input_pane_moved_by_others_count,
                                },
                            );
                        }
                        RuntimeEvent::HostDragAndDrop {
                            drag_and_drop_message,
                            ..
                        } => handle_host_drag_and_drop(
                            client,
                            uplink,
                            drag_and_drop_message,
                            read_stamp,
                            last_mouse_frame,
                        ),
                        RuntimeEvent::CellSize { cell_size, .. } => {
                            let _ = cell_size_query.accept_cell_size_reply(cell_size);
                        }
                        RuntimeEvent::OuterTerminalFocusChanged {
                            is_terminal_focused,
                            ..
                        } => {
                            client.handle_outer_terminal_focus_change(is_terminal_focused);
                        }
                        RuntimeEvent::MouseInput { mouse_input, .. } => {
                            client.close_tooltip();
                            let Some(mouse_frame) = last_mouse_frame else {
                                continue;
                            };
                            if let Some(card_input_action) =
                                client.handle_prompt_card_mouse(mouse_input, mouse_frame)
                            {
                                uplink.submit_placement_input_action(
                                    client,
                                    card_input_action,
                                    None,
                                );
                            }
                        }
                        // A resize is dropped and not recorded; the new link
                        // reads the terminal's size itself.
                        _ => {}
                    }
                }
                send_pane_key_inputs(client, uplink, &mut pane_key_inputs, read_stamp);
            }
        }
    };
    is_newest_attempt_superseded.store(true, Ordering::SeqCst);
    client.set_link_status(LinkStatus::Linked);
    let joined_session = rejoin_result?;
    if let LinkRecovery::Redial(_) = link_recovery {
        client.show_reconnected_tag(Instant::now());
    }
    screen.refresh(client, active_tab_id);
    Ok(joined_session)
}

/// Whether `runtime_event` is a key that went down or repeats.
fn is_key_press(runtime_event: &RuntimeEvent) -> bool {
    matches!(
        runtime_event,
        RuntimeEvent::KeyInput { key_input, .. }
            if key_input.key_event_kind != KeyEventKind::Release
    )
}

/// Run `attempt_rejoin` on its own `koshi-attach-rejoin` thread, and put its
/// answer on the loop's channel through `incoming_sender` as
/// [`Incoming::RejoinAttemptEnded`]. The returned flag, set by the caller, says
/// that a newer attempt took the place of this one.
///
/// A panic in `attempt_rejoin` answers [`RejoinAnswer::Ended`] carrying
/// [`AttachmentEnding::LinkLost`]. An answer that the loop no longer reads is
/// dropped: a connection it joined sends `Leaving { is_returning: true }`,
/// then closes, as [`JoinedSessionGuard`] states.
fn spawn_rejoin_attempt(
    attempt_rejoin: AttemptRejoin,
    incoming_sender: mpsc::SyncSender<Incoming>,
) -> Arc<AtomicBool> {
    let is_superseded = Arc::new(AtomicBool::new(false));
    let is_attempt_superseded = Arc::clone(&is_superseded);
    let _ = thread::Builder::new()
        .name("koshi-attach-rejoin".to_string())
        .spawn(move || {
            let rejoin_answer =
                catch_unwind(AssertUnwindSafe(|| attempt_rejoin(&is_attempt_superseded)))
                    .unwrap_or_else(|_| {
                        RejoinAnswer::Ended(AttachmentEnding::LinkLost(Box::new(CliError::Runtime {
                        detail: String::from(
                            "the attempt to reach the session again stopped on an internal error",
                        ),
                    })))
                    });
            let _ = incoming_sender.send(Incoming::RejoinAttemptEnded {
                rejoin_answer,
                is_superseded: is_attempt_superseded,
            });
        })
        .expect("spawn attach rejoin thread");
    is_superseded
}

/// The answer one redial gives the loop: [`RejoinAnswer::Joined`] for a dial
/// that joined; [`RejoinAnswer::Unreachable`] for a
/// [`CliError::ServerCertificateMismatch`], where another machine holds the
/// address on the network this machine is in; [`RejoinAnswer::Ended`] for a [`DialError::Refused`], which every
/// identical dial gets again, carrying
/// [`AttachmentEnding::RemoteRefusedThisBuild`] with the claim on `client_id` and
/// `resume_token` when the refusal names the build of this koshi
/// ([`is_build_refusal`]), and [`AttachmentEnding::LinkLost`] otherwise; and
/// [`RejoinAnswer::Unreachable`] for a
/// [`DialError::Unreachable`] or a [`DialError::Restarting`].
fn build_redial_answer(
    dial_result: Result<JoinedSession, DialError>,
    client_id: ClientId,
    resume_token: Option<&ConnectionToken>,
) -> RejoinAnswer {
    match dial_result {
        Ok(joined_session) => RejoinAnswer::Joined(Box::new(
            JoinedSessionGuard::from_joined_session(joined_session),
        )),
        Err(DialError::Refused(
            certificate_mismatch @ CliError::ServerCertificateMismatch { .. },
        )) => RejoinAnswer::Unreachable(certificate_mismatch),
        Err(DialError::Refused(dial_refusal)) => {
            tracing::warn!(%dial_refusal, "the server refused this client's dial");
            RejoinAnswer::Ended(if is_build_refusal(&dial_refusal) {
                AttachmentEnding::RemoteRefusedThisBuild {
                    refusal: Box::new(dial_refusal),
                    rejoin_claim: build_rejoin_claim(client_id, resume_token),
                }
            } else {
                AttachmentEnding::LinkLost(Box::new(dial_refusal))
            })
        }
        Err(DialError::Unreachable(dial_failure) | DialError::Restarting(dial_failure)) => {
            RejoinAnswer::Unreachable(dial_failure)
        }
    }
}

/// Answer one binding that fired while this viewer has no link, against the
/// action table. Returns [`ControlFlow::Break`] for the quit binding, holding
/// nothing, and [`ControlFlow::Continue`] for every other binding.
///
/// An action that runs while input is held ([`is_run_while_input_is_held`])
/// runs on `client` at once with no painted frame
/// ([`Client::apply_client_action`]), and what it asks goes through
/// [`Uplink::submit_placement_input_action`]. Every other binding is held as
/// [`build_held_binding`] builds it ([`Uplink::send_held_input`]). A binding that [`refuse_stale_fired_action`]
/// refuses, and an action the table refuses, are held as nothing.
fn hold_fired_binding(
    client: &mut Client,
    uplink: &mut Uplink,
    fired_action: FiredAction,
) -> ControlFlow<()> {
    if refuse_stale_fired_action(client, &fired_action) {
        return ControlFlow::Continue(());
    }
    let Ok(dispatch_plan) = uplink.resolve_action_plan(client, &fired_action.action_reference)
    else {
        return ControlFlow::Continue(());
    };
    if is_quit_dispatch_plan(&dispatch_plan) {
        return ControlFlow::Break(());
    }
    if let DispatchPlan::ClientAction(client_action_kind) = dispatch_plan {
        if is_run_while_input_is_held(client_action_kind) {
            let placement_input_action = client.apply_client_action(client_action_kind, None);
            uplink.submit_placement_input_action(
                client,
                placement_input_action,
                Some(&fired_action),
            );
            return ControlFlow::Continue(());
        }
    }
    let held_input = build_held_binding(client, dispatch_plan, fired_action);
    uplink.send_held_input(client, held_input);
    ControlFlow::Continue(())
}

/// Whether `client_action_kind` runs at once while input is held: a
/// keybinding hint popup action
/// ([`ClientActionKind::is_keybinding_hint_popup_action`]), and the file upload
/// card's actions `core:upload-pasted-files`, `core:paste-pasted-text` and
/// `core:stop-file-upload`.
fn is_run_while_input_is_held(client_action_kind: ClientActionKind) -> bool {
    client_action_kind.is_keybinding_hint_popup_action()
        || matches!(
            client_action_kind,
            ClientActionKind::UploadPastedFiles
                | ClientActionKind::PastePastedText
                | ClientActionKind::StopFileUpload
        )
}

/// The held input of the binding `fired_action` whose plan is
/// `dispatch_plan`: a lock binding is a [`HeldInput::LockCommand`] for the
/// lock mode it sets from `client`'s lock mode, under a new command id, and
/// switches `client` to that mode at once, as [`Client::apply_lock_command`]
/// says. Every other binding is its [`HeldInput::FiredBinding`].
fn build_held_binding(
    client: &mut Client,
    dispatch_plan: DispatchPlan,
    fired_action: FiredAction,
) -> HeldInput {
    let Some(lock_mode) = find_lock_mode_set_by(&dispatch_plan, client.get_lock_mode()) else {
        return HeldInput::FiredBinding {
            dispatch_plan,
            fired_action,
        };
    };
    let lock_command_id = CommandId::new();
    let lock_state_before_command = (client.get_lock_mode(), client.get_pending_lock_command_id());
    client.apply_lock_command(lock_command_id, lock_mode);
    HeldInput::LockCommand {
        lock_command_id,
        lock_mode,
        fired_action,
        lock_state_before_command,
    }
}

/// End every forward of `uplink`, waiting up to
/// [`MAX_QUIT_WRITE_WAIT_DURATION`] for the forward worker. Then close
/// `uplink`'s request queue behind the `core:quit` it holds, wait up to
/// [`MAX_QUIT_WRITE_WAIT_DURATION`] for its writer thread to hand every queued
/// request to the socket, and return [`AttachmentEnding::Detached`].
fn leave_after_quit(uplink: &mut Uplink) -> AttachmentEnding {
    if !uplink.end_all_forwards(Instant::now() + MAX_QUIT_WRITE_WAIT_DURATION) {
        tracing::warn!("the forward worker did not end its forwards in time; leaving anyway");
    }
    if !uplink.drain_request_queue(Instant::now() + MAX_QUIT_WRITE_WAIT_DURATION) {
        tracing::warn!("the connection did not take the quit in time; leaving without it");
    }
    AttachmentEnding::Detached
}

/// Read the terminal's size, record it on `client`, and report the viewport and
/// built-in pane area on `uplink`'s connection.
///
/// The `Resize` carries `Reported(viewport.rows - 2)`, with rows saturating at
/// zero. An `80x24` terminal therefore reports an `80x22` pane area.
///
/// `locally_measured_cell_size` is the cell measurement already in hand. A fresh
/// CSI 16t reply is requested only when it carries no usable pixel dimensions.
fn report_terminal_size_with_cell_size(
    client: &mut Client,
    uplink: &mut Uplink,
    cell_size_query: &mut terminal::CellSizeQuery,
    locally_measured_cell_size: Option<PixelCellSize>,
) {
    let viewport_size = get_terminal_viewport_size();
    let needs_cell_size_query =
        cell_size_query.update_cell_size_for_resize(locally_measured_cell_size);
    let current_cell_size = cell_size_query.get_current_cell_size();
    client.set_viewport_size(viewport_size);
    uplink.send_request(IpcRequestKind::Resize {
        viewport_size,
        pane_area: Some(compute_core_pane_area(viewport_size)),
        can_pan_panes: false,
        cell_size: current_cell_size,
    });
    if needs_cell_size_query {
        cell_size_query.request_cell_size();
    }
}

/// The session a listing settles on, picked from the sessions running for this
/// user and the rows in `remote`.
///
/// The local rows are the ones `koshi list-sessions` prints, from the same sweep
/// of the runtime directory, so nothing here probes anything that listing does
/// not. `remote` holds one row per session on a saved server that answered,
/// each carrying that server in its `server` field; a picker for a session
/// switch passes none. A single local row is the answer on its own.
/// Every other non-empty listing — several rows, or one row on a saved server —
/// is printed and the number typed on stdin selects the row. This runs before
/// the terminal enters raw mode, so the prompt is a plain stdin read.
///
/// When a session that is listening could not answer, a list of under two
/// local rows reports that session and settles on no row.
///
/// The answer names where the picked row sat. The local rows come first and
/// `remote` follows, so a place past the local count is
/// [`SessionSelection::Remote`] at that many places into `remote`.
fn select_session(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    remote_session_rows: Vec<SessionRow>,
) -> Result<SessionSelection, CliError> {
    let discovered_sessions =
        discovery::fetch_all_session_overviews(runtime_directory, shared_sessions_base_directory);
    discovery::print_gap_notes(&discovered_sessions.gap_notes);
    let mut session_rows = discovery::build_session_rows(&discovered_sessions);
    if session_rows.len() < 2 && !discovered_sessions.is_complete() {
        return Err(
            discovered_sessions.build_unanswered_error("cannot tell which session to attach to")
        );
    }
    let local_row_count = session_rows.len();
    session_rows.extend(remote_session_rows);
    if session_rows.is_empty() {
        return Err(CliError::NoSessions);
    }
    let selected_row_index =
        if is_single_local_session_selection(session_rows.len(), local_row_count) {
            0
        } else {
            parse_session_selection(
                session_rows.len(),
                &prompt_for_session_selection(&session_rows, None)?,
            )?
        };
    let selected_session_row = &session_rows[selected_row_index];
    Ok(match selected_row_index.checked_sub(local_row_count) {
        Some(remote_row_index) => SessionSelection::Remote(remote_row_index),
        None => SessionSelection::Local(format_session_target(
            selected_session_row.session_id,
            selected_session_row.owner_user_id,
        )),
    })
}

/// Whether a listing of `session_row_count` rows, the first
/// `local_session_row_count` of them on this machine, settles on its only row
/// without asking: exactly one row, and that row is local. A single remote
/// row, and every longer listing, is asked.
fn is_single_local_session_selection(
    session_row_count: usize,
    local_session_row_count: usize,
) -> bool {
    session_row_count == 1 && local_session_row_count == 1
}

/// Which row a listing settled on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionSelection {
    /// A session on this machine, named by its id. A session that another
    /// user's folder of the shared directory advertises is named by
    /// `<user id>/<session id>`.
    Local(String),
    /// A session on a saved server: where in the listing's `remote` rows it sat.
    Remote(usize),
}

/// Where in `session_rows` a listing settles. A list of one row settles on it
/// without printing anything; a longer list is printed by
/// [`prompt_for_session_selection`] and the number typed on stdin names the row.
///
/// # Errors
/// [`CliError::NoSessions`] for an empty `session_rows`. [`CliError::InvalidArgs`] when
/// stdin cannot be read, and when the line is not one of the listed numbers.
fn select_session_index(session_rows: &[SessionRow]) -> Result<usize, CliError> {
    match session_rows {
        [] => Err(CliError::NoSessions),
        [_] => Ok(0),
        many_session_rows => parse_session_selection(
            many_session_rows.len(),
            &prompt_for_session_selection(many_session_rows, None)?,
        ),
    }
}

/// Print one numbered line per session — number, name, the text
/// [`format_session_target`] gives for its id and user id, and for a session
/// on a saved server `(remote: <server>)` — and read back the line the user
/// answers with. The prompt names the range, `[1-3]`, or `[1]` for a single
/// row.
///
/// A line that cannot be read names the number that was expected.
fn prompt_for_session_selection(
    session_rows: &[SessionRow],
    new_session_row: Option<&str>,
) -> Result<String, CliError> {
    for (row_number, session_row) in session_rows.iter().enumerate() {
        match &session_row.server_name_or_address {
            Some(server_name_or_address) => {
                println!(
                    "{}) {} {} (remote: {server_name_or_address})",
                    row_number + 1,
                    session_row.session_name,
                    session_row.session_id
                );
            }
            None => println!(
                "{}) {} {}",
                row_number + 1,
                session_row.session_name,
                format_session_target(session_row.session_id, session_row.owner_user_id)
            ),
        }
    }
    if let Some(new_session_row) = new_session_row {
        println!("{}) {new_session_row}", session_rows.len() + 1);
    }
    let row_count = session_rows.len() + usize::from(new_session_row.is_some());
    let session_selection_range = match row_count {
        1 => String::from("1"),
        row_count => format!("1-{row_count}"),
    };
    print!("attach to which session? [{session_selection_range}] ");
    let _ = io::stdout().flush();
    let mut session_selection_line = String::new();
    io::stdin()
        .read_line(&mut session_selection_line)
        .map_err(|input_read_error| CliError::InvalidArgs {
            detail: format!(
                "expected a session number 1 to {row_count}, and stdin could not be read: \
                 {input_read_error}"
            ),
        })?;
    Ok(session_selection_line)
}

/// Where in a listing of `row_count` rows it settles: the place the number on
/// `session_selection_line` names.
///
/// A `row_count` of 0 is [`CliError::NoSessions`]; a number outside
/// `1..=row_count`, and a line that is not a number, are
/// [`CliError::InvalidArgs`] naming the range.
fn parse_session_selection(
    row_count: usize,
    session_selection_line: &str,
) -> Result<usize, CliError> {
    if row_count == 0 {
        return Err(CliError::NoSessions);
    }
    let trimmed_session_selection = session_selection_line.trim();
    trimmed_session_selection
        .parse::<usize>()
        .ok()
        .and_then(|session_number| {
            let session_index = session_number.checked_sub(1)?;
            (session_index < row_count).then_some(session_index)
        })
        .ok_or_else(|| CliError::InvalidArgs {
            detail: format!(
                "`{trimmed_session_selection}` is not one of the listed sessions. Expected a number 1 to {row_count}."
            ),
        })
}

/// Ask the router where the session `selector` names listens, starting a
/// router first when none is running.
///
/// A value that reads as a session id (`session-<uuid>` or a bare UUID) is
/// that id; anything else is a display name for the router to match.
fn lookup_session_address(
    runtime_directory: &Path,
    selector: &str,
) -> Result<SessionAddress, CliError> {
    let session_selector = build_session_selector(selector);
    match submit_router_request(
        runtime_directory,
        RouterRequestKind::AttachLookup { session_selector },
    )? {
        RouterResult::Found(session_address) => Ok(session_address),
        RouterResult::Error(refusal) => Err(CliError::IpcUnavailable {
            detail: refusal.message,
        }),
        unexpected_result => Err(CliError::IpcUnavailable {
            detail: format!(
                "the router answered an attach lookup with {}",
                unexpected_result.get_wire_name()
            ),
        }),
    }
}

/// What the user typed, as the selector both the router and a remote server
/// resolve: a `session-<uuid>` id or a bare UUID is that id, and anything else
/// is a display name for the far side to match.
fn build_session_selector(selector: &str) -> SessionSelector {
    match parse_prefixed_uuid(selector, "session") {
        Ok(uuid) => SessionSelector::SessionId(SessionId::from_uuid(uuid)),
        Err(_) => SessionSelector::SessionName(selector.to_string()),
    }
}

/// Join the session on an open connection, given as its two halves: write the
/// Hello and a `Prepare` carrying the Attach back to back on `writer`, then
/// read both replies in order on `reader`. Each half keeps the deadline the
/// caller set on it until then. Once the session answers `Prepared`, write the
/// `Commit`, numbered 3, and read the Attach's answer, both with
/// `commit_timeout` from the moment the `Commit` is written; `None` waits
/// however long it takes. Returns the client the server minted for this
/// terminal, the session it says that client joined, and the secret this
/// attach minted.
///
/// A join that ends before the `Commit` is written leaves no client behind in
/// the session.
///
/// The client names no identity of its own — the server mints the client id
/// and answers with it — so every value comes from the reply.
///
/// `resume_client_id` names the client record to come back as: a client returning after
/// the session replaced its own process image carries it, and a first join
/// leaves it `None`. `resume_token` is the secret that record's last attach
/// minted, presented as the proof of that claim, and a first join leaves it
/// `None`. The server hands that record back when the swap carried it and no
/// attach has claimed it since, the tab that record was viewing still exists,
/// and the token is the one that record's last attach minted, and mints a
/// fresh client otherwise. Either way, the caller holds the returned id from
/// here. `placement_preview_target` is the placement target the client
/// previews, and a first join leaves it `None`. `painted_input_view` is the
/// input fields of the newest frame the client painted, and a first join
/// leaves it `None`. `is_viewer_local_input_mode_on` says whether the client
/// keeps its keys in a local input mode, and a first join leaves it `false`.
/// Once it reads the `Attached` answer, it writes `AttachAnswerReceived`,
/// numbered `4`.
///
/// # Errors
/// [`DialError::Unreachable`] when the Hello or the `Prepare` could not be
/// written, or a reply to them could not be read. [`DialError::Unreachable`]
/// carrying [`CliError::CommittedRequestUnanswered`] when the `Commit` could
/// not be written or its answer could not be read: the session may still
/// attach the client. The same error when `AttachAnswerReceived` could not be
/// written, after which the session holds the client.
/// [`DialError::Restarting`] carrying [`CliError::SessionRestarting`] when the session refused the `Prepare` or
/// the `Commit` while it replaces its process image: the session holds no
/// client for this join. [`DialError::Refused`] for every other reply that
/// arrived and does not join: a refused Hello, a protocol version this build
/// does not accept, a refused `Prepare` or Attach, and an answer of another
/// kind, which carries [`CliError::CommittedRequestUnanswered`] after the
/// `Commit`.
#[allow(clippy::too_many_arguments)]
fn join_session(
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    connection_token: &ConnectionToken,
    resume_client_id: Option<ClientId>,
    resume_token: Option<&ConnectionToken>,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    placement_preview_target: Option<PanePlacementPreviewTarget>,
    painted_input_view: Option<PaintedInputView>,
    is_viewer_local_input_mode_on: bool,
    viewer_consent: ViewerConsent,
    commit_timeout: Option<Duration>,
    dial_stop: Option<&TransferStop>,
) -> Result<SessionAttachAnswer, DialError> {
    let hello = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::build_hello_request(connection_token.clone()),
    };
    writer.send(&hello).map_err(build_link_failure)?;
    writer
        .send(&build_attach_prepare_request(
            resume_client_id,
            resume_token,
            attach_settings,
            cell_size,
            None,
            placement_preview_target,
            painted_input_view,
            is_viewer_local_input_mode_on,
            viewer_consent,
        ))
        .map_err(build_link_failure)?;

    talk::parse_session_hello_answer(reader.recv_answer().map_err(build_link_failure)?)
        .map_err(DialError::Refused)?;
    validate_attach_prepare_answer(reader.recv_answer().map_err(build_link_failure)?)?;
    let attach_result = ipc_client::commit_prepared_request(reader, writer, 3, commit_timeout)
        .map_err(DialError::Unreachable)?;
    let attach_answer =
        parse_attached_session(attach_result).map_err(DialError::from_session_refusal)?;
    // The session holds this client from the receipt on, and a client it
    // holds is left with `Leaving`.
    if let Some(dial_stop) = dial_stop {
        dial_stop.keep_attempt_connection();
    }
    writer
        .send(&build_attach_answer_received_request())
        .map_err(build_committed_attach_failure)?;
    Ok(attach_answer)
}

/// The `AttachAnswerReceived` this client writes, numbered 4, right after it
/// reads the `Attached` answer of a join.
fn build_attach_answer_received_request() -> IpcRequest {
    IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::AttachAnswerReceived,
    }
}

/// What this terminal asks of the session at every attach, besides the cell
/// size each dial measures again: the image protocols its terminal proved it
/// can receive, and its `max-frames-per-second`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttachSettings {
    /// The image protocols the terminal proved it can receive.
    graphics_support: terminal::GraphicsSupport,
    /// The most frames a second the session sends this terminal, from `30`
    /// to `120`.
    max_frames_per_second: u16,
}

/// The `Prepare` this client writes, numbered 2, carrying its Attach: the
/// request that follows the Hello on every connection into a session.
///
/// `resume_client_id` names the client record to come back as, and is `None` on a first
/// join. `resume_token` is the secret the last attach minted, presented to get
/// that attach's view back, and is `None` on a first join and whenever no
/// token was minted. `link_timeout_ms` is `remote-link-timeout-ms` on a link
/// to another machine, and the session writes this client a `Pong` whenever it
/// has written it nothing for a third of it. It is `None` on this machine,
/// where the session writes no `Pong`. `placement_preview_target` is the
/// placement target the client previews, and is `None` on a first join.
/// `painted_input_view` is the input fields of the newest frame the client
/// painted, and is `None` on a first join. `is_viewer_local_input_mode_on`
/// says whether the client keeps its keys in a local input mode, and is
/// `false` on a first join.
/// Reports the pane area left by the built-in two-row UI.
#[allow(clippy::too_many_arguments)]
fn build_attach_prepare_request(
    resume_client_id: Option<ClientId>,
    resume_token: Option<&ConnectionToken>,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    link_timeout_ms: Option<u32>,
    placement_preview_target: Option<PanePlacementPreviewTarget>,
    painted_input_view: Option<PaintedInputView>,
    is_viewer_local_input_mode_on: bool,
    viewer_consent: ViewerConsent,
) -> IpcRequest {
    let viewport_size = get_terminal_viewport_size();
    IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::Prepare(Box::new(IpcRequestKind::Attach {
            viewport_size,
            resume_client_id,
            resume_token: resume_token.cloned(),
            pane_area: Some(compute_core_pane_area(viewport_size)),
            can_pan_panes: false,
            graphics_capabilities: attach_settings
                .graphics_support
                .build_graphics_capabilities(),
            cell_size,
            link_timeout_ms,
            max_frames_per_second: attach_settings.max_frames_per_second,
            placement_preview_target,
            painted_input_view,
            is_viewer_local_input_mode_on,
            viewer_consent,
        })),
    }
}

/// The client the server minted for this terminal, the session it says that
/// client joined, the secret this attach minted, and the session's
/// notification queue, out of `attach_result`, the answer to the `Commit` that
/// ran this client's Attach.
///
/// An answer that echoes no pane area is taken as it stands, and logs one
/// debug line.
///
/// # Errors
/// What [`talk::build_peer_refusal_error`] gives for a refusal, and
/// [`CliError::CommittedRequestUnanswered`] naming the reply for an answer of
/// another kind: the session may hold a client for this attach.
fn parse_attached_session(attach_result: IpcResult) -> Result<SessionAttachAnswer, CliError> {
    match attach_result {
        IpcResult::Attached {
            client_id,
            session_id,
            notification_queue,
            held_panes,
            resume_token,
            pane_area,
            client_origin,
            session_os_family,
            last_taken_request_id,
            session_uptime,
        } => {
            if pane_area.is_none() {
                tracing::debug!("the session echoed no pane area in its attach answer");
            }
            Ok(SessionAttachAnswer {
                client_id,
                session_id,
                resume_token,
                notification_queue,
                held_panes,
                client_origin,
                session_os_family,
                last_taken_request_id,
                session_uptime,
            })
        }
        IpcResult::Error(refusal) => Err(talk::build_peer_refusal_error(&refusal)),
        unexpected_result => Err(CliError::CommittedRequestUnanswered {
            detail: talk::SESSION_PEER_WORDS
                .format_unexpected_reply_detail(unexpected_result.get_wire_name()),
        }),
    }
}

/// Take `notification_queue`, the queue of session `session_id`, with
/// `held_panes`, every pane the session holds, as an attach answer or a
/// `Resync` carried them, into `client`'s notification history
/// ([`Client::take_session_notification_queue`]). `is_pane_drawn` says
/// whether the frame on the viewer's screen draws a pane's content. A queue
/// the history does not take changes nothing and logs one warning.
fn apply_session_notification_queue(
    client: &mut Client,
    session_id: SessionId,
    notification_queue: &NotificationQueue,
    held_panes: &[HeldPane],
    is_pane_drawn: &dyn Fn(PaneId) -> bool,
) {
    if let Err(take_error) = client.take_session_notification_queue(
        session_id,
        notification_queue,
        held_panes,
        is_pane_drawn,
    ) {
        tracing::warn!(%take_error, "the session's notification queue was not taken");
    }
}

/// Come back to a session that is replacing its own process image: wait for its
/// new socket, connect to it, and join again as `client_id`, presenting
/// `resume_token`, all before `restart_deadline`. Returns the connection
/// joined, carrying the client the session answered with, the token of the
/// new socket, and the resume token the join minted. The connection carries no
/// deadline once joined.
///
/// The client is `client_id` when the session handed that record back, and a
/// fresh client the session minted otherwise.
///
/// The Attach carries `placement_preview_target`, the placement target the
/// client previews, `painted_input_view`, the input fields of the newest
/// frame the client painted, and `is_viewer_local_input_mode_on`, whether the
/// client keeps its keys in a local input mode.
///
/// `connection_token` is the token this client attached under; the wait watches it for a
/// change. A new socket whose session refuses the join while it replaces its
/// process image once more is left the same way: the wait watches that
/// socket's token for a change. The connect, the writes of the Hello and of
/// the `Prepare` carrying the Attach, and the reads of both replies each end
/// at `restart_deadline`. The `Commit` that runs the Attach and the read of
/// its answer end [`RESTART_WINDOW_DURATION`] after the `Commit` starts to be
/// written.
///
/// `Err` carries the ending the attachment reports.
/// [`AttachmentEnding::RestartedIntoIncompatibleBuild`] when the new socket
/// refuses this build's protocol version, carrying `client_id` and
/// `resume_token` as its claim, or no claim when `resume_token` is `None`.
/// [`AttachmentEnding::RefusedAfterRestart`] carrying the refusal when the new
/// socket answers the join with any other refusal.
/// [`AttachmentEnding::Restarting`] for every other way the client cannot come
/// back: another local user's session, which advertises no endpoint file this
/// user can read; a session that has not come back, or not answered the join,
/// by `restart_deadline`; and a new socket that refuses the connection, or that
/// breaks before it answers the join.
#[allow(clippy::too_many_arguments)]
fn rejoin_session(
    runtime_directory: &Path,
    session_id: SessionId,
    client_id: ClientId,
    connection_token: &ConnectionToken,
    resume_token: Option<&ConnectionToken>,
    restart_deadline: Instant,
    attach_settings: AttachSettings,
    cell_size: Option<PixelCellSize>,
    placement_preview_target: Option<PanePlacementPreviewTarget>,
    painted_input_view: Option<PaintedInputView>,
    is_viewer_local_input_mode_on: bool,
    should_show_system_notifications: bool,
) -> Result<JoinedSession, AttachmentEnding> {
    let viewer_consent = ViewerConsent {
        can_server_act_on_viewer: false,
        should_auto_forward_ports: false,
        can_server_write_clipboard: true,
        should_show_system_notifications,
    };
    if connection_token.expose_secret().is_empty() {
        tracing::warn!(
            %session_id,
            "another local user's session is restarting, and this user cannot read its endpoint file"
        );
        return Err(AttachmentEnding::Restarting);
    }
    let mut replaced_connection_token = connection_token.clone();
    loop {
        let Some(endpoint) = ipc_client::wait_for_new_session_endpoint(
            runtime_directory,
            session_id,
            Some(&replaced_connection_token),
            restart_deadline,
        ) else {
            tracing::warn!(%session_id, "the session advertised no new socket after its restart");
            return Err(AttachmentEnding::Restarting);
        };
        let (mut reader, mut writer) =
            ipc_client::connect_to_session(&endpoint, session_id, Some(restart_deadline))
                .map_err(|connection_error| {
                    tracing::warn!(%connection_error, "could not reach the restarted session");
                    AttachmentEnding::Restarting
                })?
                .split();
        reader.set_deadline(Some(restart_deadline));
        writer.set_deadline(Some(restart_deadline));
        let join_result = join_session(
            &mut reader,
            &mut writer,
            &endpoint.connection_token,
            Some(client_id),
            resume_token,
            attach_settings,
            cell_size,
            placement_preview_target,
            painted_input_view,
            is_viewer_local_input_mode_on,
            viewer_consent,
            Some(RESTART_WINDOW_DURATION),
            None,
        );
        let attach_answer = match join_result {
            Ok(attach_answer) => attach_answer,
            Err(DialError::Restarting(join_refusal)) => {
                tracing::info!(%join_refusal, "the restarted session is replacing its image again");
                replaced_connection_token = endpoint.connection_token;
                continue;
            }
            Err(DialError::Refused(join_refusal @ CliError::ProtocolVersionRefused { .. })) => {
                tracing::warn!(%join_refusal, "the restarted session refused this client");
                return Err(AttachmentEnding::RestartedIntoIncompatibleBuild {
                    rejoin_claim: build_rejoin_claim(client_id, resume_token),
                });
            }
            Err(DialError::Refused(join_refusal)) => {
                tracing::warn!(%join_refusal, "the restarted session refused this client");
                return Err(AttachmentEnding::RefusedAfterRestart(Box::new(
                    join_refusal,
                )));
            }
            Err(DialError::Unreachable(join_failure)) => {
                tracing::warn!(%join_failure, "could not reach the restarted session");
                return Err(AttachmentEnding::Restarting);
            }
        };
        reader.set_deadline(None);
        writer.set_deadline(None);
        return Ok(JoinedSession {
            reader,
            writer,
            connection_token: endpoint.connection_token,
            attach_answer,
            attach_answered_at: MachineUptime::read(),
            transfer_ticket: None,
            attach_viewer_consent: viewer_consent,
            local_address: None,
            server_access: None,
        });
    }
}

/// This terminal's size in cells, or [`FALLBACK_VIEWPORT`] when it has none to
/// report.
fn get_terminal_viewport_size() -> Size {
    match size() {
        Ok((column_count, row_count)) => Size {
            column_count,
            row_count,
        },
        Err(size_read_error) => {
            tracing::warn!(%size_read_error, "could not read the terminal size");
            FALLBACK_VIEWPORT
        }
    }
}

/// The answer check of a link that leaves from `local_address`, and
/// `frame_reader`, the reading half of that link ([`LinkCheck::start`]). No
/// check, and `frame_reader` as given, with no `local_address`.
fn start_link_check(
    frame_reader: FrameReader,
    local_address: Option<SocketAddr>,
) -> (FrameReader, Option<LinkCheck>) {
    match local_address {
        Some(local_address) => {
            let (frame_reader, link_check) = LinkCheck::start(frame_reader, local_address);
            (frame_reader, Some(link_check))
        }
        None => (frame_reader, None),
    }
}

/// Read the session's frames on their own thread and put each on the loop's
/// channel. A failed read is put there too and ends the thread: it is the
/// frame the loop classifies as a death.
///
/// The thread owns the connection's [`PaintedUpdateReceiver`]. Each painted
/// update is applied here, and its last part puts one [`Incoming::Painted`]
/// on the channel. A painted update that does not decode or apply is a
/// failed read. Each image chunk frame goes on the channel as one
/// [`Incoming::ImageChunk`] that holds the frame as read.
///
/// A frame this build has no variant for, JSON or binary, is dropped here and
/// never reaches the loop. It comes from a newer session server, and the
/// frames around it still draw.
///
/// `connection_index` numbers the connection being read, and every frame carries it,
/// so the loop can tell this reader's frames from those of a connection it has
/// already left.
fn spawn_frame_reader(
    mut frame_reader: FrameReader,
    connection_index: u64,
    incoming_sender: mpsc::SyncSender<Incoming>,
) {
    let _ = thread::Builder::new()
        .name("koshi-attach-reader".to_string())
        .spawn(move || {
            let mut painted_update_receiver = PaintedUpdateReceiver::new();
            loop {
                let session_frame_result = frame_reader
                    .recv_message_or_binary::<IncomingEvent>()
                    .and_then(|received_frame| {
                        painted_update_receiver.accept_session_frame(received_frame)
                    });
                let incoming_frame = match session_frame_result {
                    Ok(None) => continue,
                    Ok(Some(SessionFrame::Event(MaybeKnown::Known(session_event)))) => {
                        Incoming::Frame {
                            connection_index,
                            session_event_result: Ok(session_event),
                        }
                    }
                    Ok(Some(SessionFrame::Event(MaybeKnown::Unknown { variant_name }))) => {
                        tracing::debug!(%variant_name, "session frame this build does not have");
                        continue;
                    }
                    Ok(Some(SessionFrame::Painted(received_painted_frame))) => Incoming::Painted {
                        connection_index,
                        received_painted_frame,
                    },
                    Ok(Some(SessionFrame::ImageChunk(image_chunk_frame))) => Incoming::ImageChunk {
                        connection_index,
                        image_chunk_frame,
                    },
                    Ok(Some(SessionFrame::ViewerSocket(viewer_socket_frame))) => {
                        Incoming::ViewerSocketFrame {
                            connection_index,
                            viewer_socket_frame,
                        }
                    }
                    Err(read_error) => Incoming::Frame {
                        connection_index,
                        session_event_result: Err(read_error),
                    },
                };
                let is_connection_broken = matches!(
                    incoming_frame,
                    Incoming::Frame {
                        session_event_result: Err(_),
                        ..
                    }
                );
                if incoming_sender.send(incoming_frame).is_err() || is_connection_broken {
                    break;
                }
            }
        })
        .expect("spawn attach reader thread");
}

/// Write the loop's requests on their own thread and give back the queue they
/// are handed to, together with the signal of the thread's end.
///
/// A write on this thread blocks until the session has taken the bytes. The
/// loop only puts the request on the queue: a session that reads slowly backs
/// the queue up, and the loop goes on reading this terminal's input.
///
/// Requests leave in the order they were queued and nothing here is folded or
/// reordered: a [`WireMouseAction::Forward`] is one report the pane's program
/// must see, and every request carries the `request_id` the session answers
/// under. The pile the loop holds is where folding happens, in
/// [`coalesce_mouse_actions`].
///
/// A request over the frame cap — a paste of more text than one frame carries —
/// is refused with nothing written, and that request alone is dropped; the next
/// one goes out. Any other failed write ends the thread, a write past the idle
/// timeout of `writer` included.
fn spawn_uplink_writer(mut writer: FrameWriter) -> UplinkWriter {
    let (request_sender, request_receiver) = mpsc::channel::<UplinkFrame>();
    let (writer_end_sender, writer_end_receiver) = mpsc::channel::<()>();
    let last_written_request_id = Arc::new(AtomicU64::new(0));
    let written_request_id = Arc::clone(&last_written_request_id);
    let _ = thread::Builder::new()
        .name("koshi-attach-writer".to_string())
        .spawn(move || {
            // Dropped when the thread ends, which disconnects
            // `writer_end_receiver`.
            let _writer_end_sender = writer_end_sender;
            for uplink_frame in request_receiver {
                match uplink_frame {
                    UplinkFrame::Request(client_request) => match writer.send(&*client_request) {
                        Ok(()) => {
                            written_request_id.store(client_request.request_id, Ordering::SeqCst);
                        }
                        Err(IpcError::FrameTooLarge {
                            frame_byte_count,
                            maximum_frame_byte_count,
                        }) => {
                            tracing::warn!(
                                frame_byte_count,
                                maximum_frame_byte_count,
                                kind = client_request.request_kind.get_request_kind_name(),
                                "request over the cap was not sent"
                            );
                        }
                        Err(write_error) => {
                            tracing::warn!(%write_error, "could not send to the session");
                            break;
                        }
                    },
                    UplinkFrame::ViewerSocketBinary {
                        frame_head,
                        frame_body,
                        byte_permit: _byte_permit,
                    } => match writer.send_binary_with_head(&frame_head, &frame_body) {
                        Ok(()) => {}
                        Err(write_error) => {
                            tracing::warn!(%write_error, "could not send a viewer socket frame");
                            break;
                        }
                    },
                }
            }
        })
        .expect("spawn attach writer thread");
    UplinkWriter {
        request_sender,
        #[cfg(test)]
        direct_request_sender: None,
        writer_end_receiver,
        last_written_request_id,
    }
}

/// How long the console control handler holds the process open on Windows
/// while the attachment ends: 3 seconds. Windows ends the process when the
/// handler returns, and 5 seconds after a console close at the latest.
#[cfg(windows)]
const CONSOLE_CLOSE_WAIT_DURATION: Duration = Duration::from_secs(3);

/// The channel of the attachment that a console control event reaches on
/// Windows, or `None` while no [`TerminalCloseWatch`] runs.
#[cfg(windows)]
static CONSOLE_CLOSE_INPUT_SENDER: std::sync::Mutex<Option<mpsc::SyncSender<TerminalInput>>> =
    std::sync::Mutex::new(None);

/// Whether a Ctrl+C or Ctrl+Break signal reached [`handle_console_control`]
/// while a [`TerminalCloseWatch`] ran, and [`end_process_after_termination_signal`]
/// has not ended the process for it yet.
#[cfg(windows)]
static HAS_RECEIVED_CONSOLE_BREAK: AtomicBool = AtomicBool::new(false);

/// The signals that end `koshi join` and `koshi forward` on Linux and macOS.
#[cfg(unix)]
pub const TERMINATION_SIGNALS: [libc::c_int; 4] =
    [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGQUIT];

/// The actions this process registers for the [`TERMINATION_SIGNALS`], once
/// per signal, on Linux and macOS.
#[cfg(unix)]
static TERMINATION_SIGNAL_ACTIONS: LazyLock<TerminationSignalActions> =
    LazyLock::new(|| TerminationSignalActions {
        should_run_default_action: Arc::new(AtomicBool::new(true)),
        received_termination_signal: Arc::new(AtomicI32::new(0)),
        registered_signals: std::sync::Mutex::new(Vec::new()),
    });

/// The two actions of each termination signal on Linux and macOS: the first
/// records the signal, and the second runs its default action while
/// `should_run_default_action` is `true`.
#[cfg(unix)]
struct TerminationSignalActions {
    /// `false` while a [`TerminalCloseWatch`] runs and has taken no
    /// termination signal; `true` otherwise.
    should_run_default_action: Arc<AtomicBool>,
    /// The termination signal that arrived last since
    /// [`take_received_termination_signal`] last ran, or `0`.
    received_termination_signal: Arc<AtomicI32>,
    /// The termination signals whose two actions are registered.
    registered_signals: std::sync::Mutex<Vec<libc::c_int>>,
}

#[cfg(unix)]
impl TerminationSignalActions {
    /// Register the two actions of `termination_signal`, and do nothing when
    /// they are already registered.
    ///
    /// # Errors
    /// The failure of `sigaction` to install signal-hook's handler.
    fn register_signal_actions(&self, termination_signal: libc::c_int) -> io::Result<()> {
        let mut registered_signals = self
            .registered_signals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if registered_signals.contains(&termination_signal) {
            return Ok(());
        }
        let received_termination_signal = Arc::clone(&self.received_termination_signal);
        // SAFETY: the action runs one store to an atomic integer, which is
        // async-signal-safe. It does not allocate, lock or panic.
        unsafe {
            signal_hook::low_level::register(termination_signal, move || {
                received_termination_signal.store(termination_signal, Ordering::SeqCst);
            })?;
        }
        signal_hook::flag::register_conditional_default(
            termination_signal,
            Arc::clone(&self.should_run_default_action),
        )?;
        registered_signals.push(termination_signal);
        Ok(())
    }
}

/// One attachment's watch for its terminal closing or its process being asked
/// to end: on Linux and macOS, every [`TERMINATION_SIGNALS`] entry this process
/// does not ignore, and on Windows, the console close, Ctrl+C and Ctrl+Break.
/// Each one puts [`RuntimeEvent::Quit`] on the loop's channel, and the loop
/// then ends as [`AttachmentEnding::TerminalGone`]. One watch runs at a time.
/// Dropping the watch stops it.
struct TerminalCloseWatch {
    /// Closes the thread that reads the termination signals.
    #[cfg(unix)]
    termination_signal_handle: signal_hook::iterator::Handle,
}

impl TerminalCloseWatch {
    /// Start the watch for the loop that reads `incoming_sender`'s channel.
    ///
    /// On Linux and macOS, each termination signal this process does not
    /// ignore gets its two [`TerminationSignalActions`], and the
    /// `koshi-attach-signal` thread reads it. The first signal the thread
    /// reads makes the next one run its default action at once. While no
    /// watch runs, a termination signal runs its default action. A signal
    /// this process ignores when the watch starts, as `nohup` makes it ignore
    /// `SIGHUP`, stays ignored, and a process that ignores all four gets no
    /// watch: the result is `None`.
    ///
    /// On Windows, `handle_console_control` takes the console close, Ctrl+C
    /// and Ctrl+Break.
    ///
    /// # Errors
    /// On Linux and macOS, the failure to read a signal's action, to register
    /// a signal, or to start the thread. On Windows, the failure of
    /// `SetConsoleCtrlHandler`.
    fn start_terminal_close_watch(
        input_sender: mpsc::SyncSender<TerminalInput>,
    ) -> io::Result<Option<TerminalCloseWatch>> {
        #[cfg(unix)]
        {
            let termination_signal_actions = &*TERMINATION_SIGNAL_ACTIONS;
            let mut watched_signals = Vec::new();
            for termination_signal in TERMINATION_SIGNALS {
                if is_signal_ignored(termination_signal)? {
                    continue;
                }
                termination_signal_actions.register_signal_actions(termination_signal)?;
                watched_signals.push(termination_signal);
            }
            if watched_signals.is_empty() {
                return Ok(None);
            }
            let mut termination_signals = signal_hook::iterator::Signals::new(&watched_signals)?;
            let termination_signal_handle = termination_signals.handle();
            let should_run_default_action =
                Arc::clone(&termination_signal_actions.should_run_default_action);
            termination_signal_actions
                .should_run_default_action
                .store(false, Ordering::SeqCst);
            let signal_thread = thread::Builder::new()
                .name("koshi-attach-signal".to_string())
                .spawn(move || {
                    for _ in termination_signals.forever() {
                        should_run_default_action.store(true, Ordering::SeqCst);
                        let _ = input_sender.send(TerminalInput {
                            runtime_events: vec![RuntimeEvent::Quit],
                            read_stamp: InputReadStamp {
                                read_at: Instant::now(),
                                painted_input_pane_moved_by_others_count: 0,
                            },
                        });
                    }
                });
            if let Err(thread_start_error) = signal_thread {
                termination_signal_actions
                    .should_run_default_action
                    .store(true, Ordering::SeqCst);
                return Err(thread_start_error);
            }
            Ok(Some(TerminalCloseWatch {
                termination_signal_handle,
            }))
        }
        #[cfg(windows)]
        {
            *CONSOLE_CLOSE_INPUT_SENDER
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(input_sender);
            // SAFETY: `handle_console_control` is a `HandlerRoutine` with the
            // signature `SetConsoleCtrlHandler` takes, and it lives for the
            // whole process.
            let is_handler_added = unsafe {
                windows_sys::Win32::System::Console::SetConsoleCtrlHandler(
                    Some(handle_console_control),
                    1,
                )
            } != 0;
            if !is_handler_added {
                *CONSOLE_CLOSE_INPUT_SENDER
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return Err(io::Error::last_os_error());
            }
            Ok(Some(TerminalCloseWatch {}))
        }
    }
}

impl Drop for TerminalCloseWatch {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            TERMINATION_SIGNAL_ACTIONS
                .should_run_default_action
                .store(true, Ordering::SeqCst);
            self.termination_signal_handle.close();
        }
        #[cfg(windows)]
        {
            // SAFETY: removes the handler `start_terminal_close_watch` added.
            unsafe {
                windows_sys::Win32::System::Console::SetConsoleCtrlHandler(
                    Some(handle_console_control),
                    0,
                );
            }
            *CONSOLE_CLOSE_INPUT_SENDER
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }
}

/// Whether this process ignores `signal`: `true` when its action is `SIG_IGN`.
///
/// # Errors
/// The failure of `sigaction` to read the action.
#[cfg(unix)]
pub fn is_signal_ignored(signal: libc::c_int) -> io::Result<bool> {
    // SAFETY: an all-zero `sigaction` is valid.
    let mut signal_action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action makes `sigaction` only write the current
    // action of `signal` into `signal_action`.
    if unsafe { libc::sigaction(signal, std::ptr::null(), &mut signal_action) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(signal_action.sa_sigaction == libc::SIG_IGN)
}

/// The termination signal that arrived since the last call, as
/// [`TerminationSignalActions`] recorded it, or `None`. The record is cleared.
#[cfg(unix)]
fn take_received_termination_signal() -> Option<libc::c_int> {
    let received_termination_signal = TERMINATION_SIGNAL_ACTIONS
        .received_termination_signal
        .swap(0, Ordering::SeqCst);
    (received_termination_signal != 0).then_some(received_termination_signal)
}

/// End this process for the termination signal an attachment took, and
/// return when it took none.
///
/// On Linux and macOS, the process ends by the default action of the signal
/// [`take_received_termination_signal`] gives, and exits with `128` plus the
/// signal number when that action does not end it. On Windows, after a Ctrl+C
/// or Ctrl+Break reached `handle_console_control`, the process exits with
/// `STATUS_CONTROL_C_EXIT` (`0xC000013A`).
fn end_process_after_termination_signal() {
    #[cfg(unix)]
    if let Some(received_termination_signal) = take_received_termination_signal() {
        let _ = signal_hook::low_level::emulate_default_handler(received_termination_signal);
        koshi_host::process_end::end_process(128 + received_termination_signal);
    }
    #[cfg(windows)]
    if HAS_RECEIVED_CONSOLE_BREAK.swap(false, Ordering::SeqCst) {
        std::process::exit(windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT);
    }
}

/// The console control handler on Windows.
///
/// A console close, Ctrl+C or Ctrl+Break puts [`RuntimeEvent::Quit`] on the
/// channel in [`CONSOLE_CLOSE_INPUT_SENDER`] and waits
/// [`CONSOLE_CLOSE_WAIT_DURATION`]. A close then returns `1`, after which
/// Windows ends the process. A Ctrl+C or Ctrl+Break sets
/// [`HAS_RECEIVED_CONSOLE_BREAK`] first, and returns `0` after the wait, which
/// runs the default handler that ends the process.
///
/// `0` comes back at once, which passes the event to the next handler, for
/// every other control event, an event with no channel, a close whose loop
/// has ended, and a Ctrl+C or Ctrl+Break that arrives after one already set
/// [`HAS_RECEIVED_CONSOLE_BREAK`].
#[cfg(windows)]
unsafe extern "system" fn handle_console_control(control_type: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT};
    let is_console_break = control_type == CTRL_C_EVENT || control_type == CTRL_BREAK_EVENT;
    if !is_console_break && control_type != CTRL_CLOSE_EVENT {
        return 0;
    }
    let input_sender = CONSOLE_CLOSE_INPUT_SENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(input_sender) = input_sender else {
        return 0;
    };
    if is_console_break && HAS_RECEIVED_CONSOLE_BREAK.swap(true, Ordering::SeqCst) {
        return 0;
    }
    let is_quit_sent = input_sender
        .send(TerminalInput {
            runtime_events: vec![RuntimeEvent::Quit],
            read_stamp: InputReadStamp {
                read_at: Instant::now(),
                painted_input_pane_moved_by_others_count: 0,
            },
        })
        .is_ok();
    if !is_quit_sent && !is_console_break {
        return 0;
    }
    thread::sleep(CONSOLE_CLOSE_WAIT_DURATION);
    if is_console_break {
        0
    } else {
        1
    }
}

/// Build the bounded queue shared by terminal input and the session reader.
fn build_incoming_channel() -> (mpsc::SyncSender<Incoming>, mpsc::Receiver<Incoming>) {
    mpsc::sync_channel(INCOMING_QUEUE_CAPACITY)
}

/// Build the bounded queue between the terminal reader and the input relay.
fn build_input_channel() -> (
    mpsc::SyncSender<TerminalInput>,
    mpsc::Receiver<TerminalInput>,
) {
    mpsc::sync_channel(INCOMING_QUEUE_CAPACITY)
}

/// Answer one event read from this terminal.
///
/// A key belongs to the viewer that received it: the keymap, the input mode and
/// any open sequence all live here. This decides what the press means, and
/// the session sees only the answer — the commands a binding runs, or the whole
/// key event to write. A release, and a key no keybinding can name, resolve
/// nothing and reach the session as they are. A key resolves against
/// `read_stamp`, the read that brought it: a key that opens a sequence that is
/// both a binding and a longer one's prefix sets that sequence's ambiguity
/// deadline one chord timeout after the read's `read_at`. Each key, paste and
/// fired binding carries the move count of `read_stamp`: the count the screen
/// showed when the input's first byte was read. A binding typed over several
/// reads carries the count of its first chord. A press that goes to the pane's
/// program also ends the selection gesture under way. A key that goes to the
/// pane is added to `pane_key_inputs`, and sends nothing. Every other key outcome
/// first sends `pane_key_inputs` as one [`IpcRequestKind::Keyboard`]
/// ([`send_pane_key_inputs`]): a fired binding, a key a sequence holds, and a
/// discarded key. The caller sends `pane_key_inputs` before any other event,
/// and at the end of the read. A resize records the viewport and
/// pane area and sends both to the session. Pasted text ends the gesture too,
/// and goes through [`Uplink::submit_paste`]: up whole, or into a paste
/// upload. The session writes it into the pane, bracketing it when that pane
/// asked for bracketed paste. A paste of more text than one frame carries
/// never leaves this terminal. While the paste upload holds input, every key
/// that goes to the pane, a key that only carries text included, every fired
/// binding and every paste goes into its hold, also under a local input mode.
///
/// [`RuntimeEvent::Quit`] never reaches here: the loop reads it as
/// [`AttachmentEnding::TerminalGone`] and stops. An input thread runs only for a terminal
/// that had keys to read, so a read failure from one is that terminal going
/// away.
///
/// `cell_size_query` holds the attachment's terminal query state: a resize
/// invalidates it and a cell-size reply settles it. A fired binding's
/// viewer-local action reads `mouse_frame`, the frame this terminal last
/// painted.
///
/// Returns [`ControlFlow::Break`] when the key fired the quit binding, after
/// `core:quit` is queued, and [`ControlFlow::Continue`] for every other event.
fn process_runtime_input_with_cell_size(
    client: &mut Client,
    uplink: &mut Uplink,
    cell_size_query: &mut terminal::CellSizeQuery,
    mouse_frame: Option<&MouseFrame>,
    runtime_event: RuntimeEvent,
    read_stamp: InputReadStamp,
    pane_key_inputs: &mut Vec<KeyInput>,
) -> ControlFlow<()> {
    match runtime_event {
        RuntimeEvent::CellSize { cell_size, .. } => {
            let (reported_cell_size, needs_cell_size_query) =
                cell_size_query.accept_cell_size_reply(cell_size);
            if needs_cell_size_query {
                cell_size_query.request_cell_size();
            }
            if let Some(reported_cell_size) = reported_cell_size {
                uplink.send_request(IpcRequestKind::CellSize {
                    cell_size: reported_cell_size,
                });
            }
        }
        RuntimeEvent::KeyInput { key_input, .. } => {
            if client.is_key_for_closed_center(read_stamp.read_at) {
                return ControlFlow::Continue(());
            }
            if key_input.key_event_kind != KeyEventKind::Release {
                client.close_tooltip();
            }
            // A release has no binding chord, and neither has a key that only
            // carries text. Such a key that is no release closes the open
            // keybinding hint popup, and no pane gets it. A local input mode
            // owns the rest while on; the focused pane gets them otherwise.
            let Some(chord) = key_input.to_binding_chord() else {
                if key_input.key_event_kind != KeyEventKind::Release
                    && client.close_keybinding_hint_popup()
                {
                    return ControlFlow::Continue(());
                }
                if client.find_viewer_local_input_mode().is_none()
                    || uplink.paste_upload.is_holding_input()
                {
                    pane_key_inputs.push(key_input);
                } else if key_input.key_event_kind != KeyEventKind::Release {
                    client.type_in_session_list_find(&key_input.associated_text);
                }
                return ControlFlow::Continue(());
            };
            match client.resolve_key(chord, read_stamp) {
                KeyOutcome::Fire(fired_action) => {
                    send_pane_key_inputs(client, uplink, pane_key_inputs, read_stamp);
                    return uplink.submit_bound_action(client, fired_action, mouse_frame);
                }
                KeyOutcome::PassThrough(_) => {
                    // The key belongs to the program in the pane, so a
                    // selection gesture over it is over.
                    client.end_mouse_selection();
                    pane_key_inputs.push(key_input);
                }
                // Held or dropped: nothing more reaches the session. A chord
                // that continues or closes a sequence the hint bar shows moves
                // the breadcrumb it draws; a chord that opens a sequence moves
                // it once the sequence's hint deadline passes. An `Esc` that
                // ends a grab-handle drag clears the breadcrumb, and the
                // floating pane is drawn where the frame places it. Any other
                // discard draws nothing.
                KeyOutcome::Pending | KeyOutcome::Discard => {
                    send_pane_key_inputs(client, uplink, pane_key_inputs, read_stamp);
                }
            }
        }
        RuntimeEvent::Resize {
            viewport_size,
            pane_area,
            cell_size,
            ..
        } => {
            let needs_cell_size_query = cell_size_query.update_cell_size_for_resize(cell_size);
            let cell_size = cell_size_query.get_current_cell_size();
            client.set_viewport_size(viewport_size);
            let pane_area = pane_area.unwrap_or_else(|| compute_core_pane_area(viewport_size));
            uplink.send_request(IpcRequestKind::Resize {
                viewport_size,
                pane_area: Some(pane_area),
                can_pan_panes: false,
                cell_size,
            });
            if needs_cell_size_query {
                cell_size_query.request_cell_size();
            }
        }
        RuntimeEvent::HostPaste { pasted_text, .. } => {
            // A paste over the keybinding hint popup closes it, and no pane
            // gets the text.
            if client.close_keybinding_hint_popup() {
                return ControlFlow::Continue(());
            }
            if client.find_viewer_local_input_mode().is_some()
                && !uplink.paste_upload.is_holding_input()
            {
                client.type_in_session_list_find(&pasted_text);
                return ControlFlow::Continue(());
            }
            // The text belongs to the program in the pane, so a selection
            // gesture over it is over.
            client.end_mouse_selection();
            uplink.answer_send_enter_question(client, false);
            uplink.submit_paste(
                client,
                pasted_text,
                read_stamp.painted_input_pane_moved_by_others_count,
                mouse_frame,
            );
        }
        RuntimeEvent::HostDragAndDrop {
            drag_and_drop_message,
            ..
        } => handle_host_drag_and_drop(
            client,
            uplink,
            drag_and_drop_message,
            read_stamp,
            mouse_frame,
        ),
        _ => {}
    }
    ControlFlow::Continue(())
}

/// Answer `drag_and_drop_message` from the outer terminal, read at
/// `read_stamp`, against `mouse_frame`, the frame this terminal last painted
/// ([`Uplink::handle_terminal_drop_message`]). A drop (`t=M`) over the open
/// keybinding hint popup closes the popup, and a drop while a local input mode
/// owns the keyboard and no flow holds input, such as pane placement mode,
/// reaches no pane: both end the drop with `t=r:o=0`, as a paste there reaches
/// no pane.
fn handle_host_drag_and_drop(
    client: &mut Client,
    uplink: &mut Uplink,
    drag_and_drop_message: koshi_input::host::DragAndDropMessage,
    read_stamp: InputReadStamp,
    mouse_frame: Option<&MouseFrame>,
) {
    if drag_and_drop_message.message_type == b'M'
        && (client.close_keybinding_hint_popup()
            || (client.find_viewer_local_input_mode().is_some()
                && !uplink.paste_upload.is_holding_input()))
    {
        uplink.paste_upload.refuse_terminal_drop();
        return;
    }
    if drag_and_drop_message.message_type == b'M' {
        uplink.answer_send_enter_question(client, false);
    }
    uplink.handle_terminal_drop_message(
        client,
        drag_and_drop_message,
        read_stamp.painted_input_pane_moved_by_others_count,
        mouse_frame,
    );
}

/// Write the drag-and-drop messages that `uplink`'s paste upload queued to
/// `terminal_writer`, the outer terminal, oldest first. A write that fails
/// drops them.
fn write_host_reply_bytes<W: Write>(uplink: &mut Uplink, terminal_writer: &mut W) {
    let host_reply_bytes = uplink.paste_upload.take_host_reply_bytes();
    if host_reply_bytes.is_empty() {
        return;
    }
    let _ = terminal_writer.write_all(&host_reply_bytes);
    let _ = terminal_writer.flush();
}

/// Run the viewer's input timers that are due at `judge_time`, in this order:
///
/// 1. An open key sequence whose ambiguity deadline passed fires. The held
///    mouse actions go up first as one round ([`flush_mouse_round`]), then the
///    commands the sequence resolves to. A viewer-local action reads
///    `mouse_frame`, the frame this terminal last painted. An open sequence
///    whose hint deadline passed shows in the hint bar from the next paint
///    ([`Client::expire_key_sequence`]).
/// 2. A placement tab hover that has lasted
///    [`PLACEMENT_TAB_HOVER_DELAY_DURATION`](crate::PLACEMENT_TAB_HOVER_DELAY_DURATION)
///    selects the tab under the pointer as the placement destination.
/// 3. A selection drag held past a pane's edge adds its due scroll step to
///    `pending_mouse_actions`, and its next step comes due one
///    `SELECTION_SCROLL_INTERVAL_DURATION` after `judge_time`.
///
/// A sequence that is both a complete binding and a longer one's prefix fires
/// when its deadline passes. The viewer fires it, and the session runs the
/// commands that come back.
///
/// Returns [`ControlFlow::Break`] when the sequence fired the quit binding,
/// after `core:quit` is queued, and runs no other timer then. Returns
/// [`ControlFlow::Continue`] otherwise.
fn expire_input_timers(
    client: &mut Client,
    uplink: &mut Uplink,
    mouse_frame: Option<&MouseFrame>,
    sent_border_moves: &mut Vec<SentBorderMove>,
    pending_mouse_actions: &mut Vec<MouseAction>,
    judge_time: Instant,
) -> ControlFlow<()> {
    if let Some(fired_action) = client.expire_key_sequence(judge_time) {
        flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
        if uplink
            .submit_bound_action(client, fired_action, mouse_frame)
            .is_break()
        {
            return ControlFlow::Break(());
        }
    }
    client.expire_placement_tab_hover(judge_time);
    if let Some(mouse_frame) = mouse_frame {
        queue_mouse_actions(
            pending_mouse_actions,
            client.expire_mouse_scroll(judge_time, mouse_frame),
        );
    }
    ControlFlow::Continue(())
}

/// Answer the events of one read of this terminal, other than its hangup,
/// oldest first, against `mouse_frame`, the frame this terminal last painted.
/// Requests leave `uplink` in the order of the inputs that caused them.
///
/// The events are judged at `terminal_input.read_stamp`: the instant the
/// input thread read them, and the move count each key, paste and binding of
/// the read carries. The loop records that it took the read
/// ([`crate::input::InputReadClock::note_input_taken`]), and every input timer due at that
/// instant runs first ([`expire_input_timers`]). Example: `<C-y>` binds
/// `core:new-tab` and opens `<C-y> a`, the chord timeout is 500 ms, and a paste
/// is read 600 ms after `<C-y>`: the `NewTab` command goes up, then the paste.
///
/// The keys of the read that go to the pane go up as one
/// [`IpcRequestKind::Keyboard`]. Any event that is not a key, and any key
/// outcome that does not go to the pane, sends the keys collected before it
/// first, so the keys after it go up as a second request. Example: `ab<C-t>cd`
/// in one read, with `<C-t>` bound to `core:new-tab`, sends `Keyboard` for `a`
/// and `b`, then `NewTab`, then `Keyboard` for `c` and `d`.
///
/// Each event, in turn:
///
/// - A mouse event that the keybinding hint popup takes
///   ([`Client::handle_keybinding_hint_popup_mouse`]) adds the actions it
///   decided to `pending_mouse_actions`. While a file upload card shows, it
///   takes every other mouse event ([`Client::handle_prompt_card_mouse`]):
///   the held mouse actions go up as one round, then what a card button asks.
///   While a paste upload holds input and shows no card, as it does while it
///   classifies the paste, every other mouse event changes nothing. A press
///   off the card of the question before an Enter drops the input that waits
///   for the answer, and then acts as the lines below say.
/// - A mouse event that the toast's close control takes
///   ([`Client::handle_notification_toast_mouse`]), then the floating pane
///   tray ([`Client::handle_floating_pane_tray_mouse`]), then the notification
///   center ([`Client::handle_notification_center_mouse`]), adds the actions
///   it decided to `pending_mouse_actions` ([`queue_mouse_actions`]).
/// - A mouse event that pane placement takes
///   ([`Client::handle_placement_mouse`]) writes the held mouse actions as one
///   round ([`flush_mouse_round`]), then sends what placement decided. An
///   unshifted left press on a placement handle opens placement.
/// - Any other mouse event adds what the viewer decided to
///   `pending_mouse_actions` ([`handle_mouse_event`]), which the pass writes at
///   its end. Before the first paint, `mouse_frame` is `None`, and a mouse
///   event changes nothing. A Ctrl+click that may name a file of the session's
///   machine writes the held mouse actions as one round and asks the session
///   ([`pane_link_click`]); its own actions stay held until the answer.
///   `shown_frame`, the content of the same paint as `mouse_frame`, gives the
///   text that the person clicked.
/// - After each mouse event that one of the three paths above took, the viewer
///   finds the hovered pane and the placement handle hover at the event's cell
///   ([`Client::update_pointer_hover`]).
/// - A terminal focus report goes to
///   [`Client::handle_outer_terminal_focus_change`], then up as
///   `TerminalFocus` when it differs from the last one this link sent
///   ([`Uplink::send_terminal_focus`]).
/// - Every other event writes the held mouse actions as one round, then sends
///   its own requests
///   ([`process_runtime_input_with_cell_size`]). A key release writes no round
///   while a Ctrl+click waits for its link.
///
/// Example: a left press on floating pane `B`, then `Tab` in floating pane
/// move mode, in one pass, write the round with `FocusPane` for `B`, then the
/// `FocusPane` that `Tab` sends.
///
/// Returns [`ControlFlow::Break`] when a key, or a sequence whose deadline
/// passed before the events were read, fired the quit binding, handling none
/// of the read's events after it, and [`ControlFlow::Continue`] otherwise.
#[allow(clippy::too_many_arguments)]
fn handle_terminal_input_event(
    client: &mut Client,
    uplink: &mut Uplink,
    cell_size_query: &mut terminal::CellSizeQuery,
    mouse_frame: Option<&MouseFrame>,
    shown_frame: Option<ShownFrame<'_>>,
    terminal_input: TerminalInput,
    sent_border_moves: &mut Vec<SentBorderMove>,
    pending_mouse_actions: &mut Vec<MouseAction>,
) -> ControlFlow<()> {
    let TerminalInput {
        runtime_events,
        read_stamp,
    } = terminal_input;
    let read_at = read_stamp.read_at;
    client.get_input_read_clock().note_input_taken(read_at);
    if expire_input_timers(
        client,
        uplink,
        mouse_frame,
        sent_border_moves,
        pending_mouse_actions,
        read_at,
    )
    .is_break()
    {
        return ControlFlow::Break(());
    }
    let mut pane_key_inputs = Vec::new();
    for runtime_event in runtime_events {
        if !matches!(runtime_event, RuntimeEvent::KeyInput { .. }) {
            send_pane_key_inputs(client, uplink, &mut pane_key_inputs, read_stamp);
        }
        match runtime_event {
            RuntimeEvent::MouseInput { mouse_input, .. } => {
                let Some(mouse_frame) = mouse_frame else {
                    continue;
                };
                if uplink.is_link_click_ended_by_mouse(mouse_input) {
                    flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
                }
                if let Some(mouse_actions) =
                    client.handle_keybinding_hint_popup_mouse(mouse_input, mouse_frame)
                {
                    queue_mouse_actions(pending_mouse_actions, mouse_actions);
                } else if let Some(mouse_actions) =
                    client.handle_session_list_mouse(mouse_input, mouse_frame, read_at)
                {
                    queue_mouse_actions(pending_mouse_actions, mouse_actions);
                } else if let Some(card_input_action) =
                    client.handle_prompt_card_mouse(mouse_input, mouse_frame)
                {
                    flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
                    uplink.submit_placement_input_action(client, card_input_action, None);
                } else if uplink.paste_upload.is_holding_input() {
                    // The paste upload classifies the paste, and the event
                    // changes nothing.
                } else {
                    if matches!(mouse_input.mouse_kind, MouseKind::Press(_)) {
                        uplink.answer_send_enter_question(client, false);
                    }
                    if let Some(mouse_actions) = client
                        .handle_notification_toast_mouse(mouse_input, mouse_frame, read_at)
                        .or_else(|| {
                            client.handle_floating_pane_tray_mouse(mouse_input, mouse_frame)
                        })
                        .or_else(|| {
                            client.handle_notification_center_mouse(
                                mouse_input,
                                mouse_frame,
                                read_at,
                            )
                        })
                    {
                        queue_mouse_actions(pending_mouse_actions, mouse_actions);
                    } else if let Some(placement_input_action) =
                        client.handle_placement_mouse(mouse_input, mouse_frame, read_at)
                    {
                        flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
                        uplink.submit_placement_input_action(client, placement_input_action, None);
                    } else {
                        let link_click_cell =
                            if uplink.can_find_pane_links && uplink.waiting_link_click.is_none() {
                                client.find_link_click_cell(mouse_input, mouse_frame)
                            } else {
                                None
                            };
                        if let Some((pane_id, grid_position, is_mouse_reported)) = link_click_cell {
                            flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
                            let clicked_text = shown_frame.and_then(|shown_frame| {
                                read_clicked_text(shown_frame, mouse_frame, pane_id, grid_position)
                            });
                            uplink.send_link_click(
                                pane_id,
                                grid_position,
                                clicked_text,
                                is_mouse_reported,
                                mouse_input.position,
                                Instant::now(),
                            );
                        }
                        handle_mouse_event(
                            client,
                            mouse_frame,
                            mouse_input,
                            read_at,
                            pending_mouse_actions,
                        );
                    }
                }
                client.update_pointer_hover(mouse_input, mouse_frame);
            }
            RuntimeEvent::OuterTerminalFocusChanged {
                is_terminal_focused,
                ..
            } => {
                flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
                client.handle_outer_terminal_focus_change(is_terminal_focused);
                uplink.send_terminal_focus(is_terminal_focused);
            }
            other_runtime_event => {
                if !uplink.is_link_click_kept_by_event(&other_runtime_event) {
                    flush_mouse_round(uplink, sent_border_moves, pending_mouse_actions);
                }
                if process_runtime_input_with_cell_size(
                    client,
                    uplink,
                    cell_size_query,
                    mouse_frame,
                    other_runtime_event,
                    read_stamp,
                    &mut pane_key_inputs,
                )
                .is_break()
                {
                    return ControlFlow::Break(());
                }
            }
        }
    }
    send_pane_key_inputs(client, uplink, &mut pane_key_inputs, read_stamp);
    ControlFlow::Continue(())
}

/// Send `pane_key_inputs`, keys of the read `read_stamp` stamped that go to
/// the pane, as one [`HeldInput::Keyboard`] with the move count of
/// `read_stamp` ([`Uplink::send_held_input`]), and leave it empty. Keys that
/// write to the pane first drop an input that waits for the answer to the
/// question before an Enter ([`Uplink::cancel_withheld_input_for_keys`]). Sends
/// nothing when it has no key.
fn send_pane_key_inputs(
    client: &mut Client,
    uplink: &mut Uplink,
    pane_key_inputs: &mut Vec<KeyInput>,
    read_stamp: InputReadStamp,
) {
    if pane_key_inputs.is_empty() {
        return;
    }
    let key_inputs = take(pane_key_inputs);
    uplink.cancel_withheld_input_for_keys(client, &key_inputs);
    uplink.send_held_input(
        client,
        HeldInput::Keyboard {
            key_inputs,
            painted_input_pane_moved_by_others_count: read_stamp
                .painted_input_pane_moved_by_others_count,
        },
    );
}

/// Draw `render_snapshot`, a painted frame whose image records are complete,
/// at the cell size `cell_size_query` holds, and adopt the mouse frame it
/// painted ([`adopt_painted_mouse_frame`]).
fn draw_completed_painted_frame<B: Backend>(
    screen: &mut Screen<B>,
    client: &mut Client,
    cell_size_query: &terminal::CellSizeQuery,
    last_mouse_frame: &mut Option<MouseFrame>,
    render_snapshot: RenderSnapshot,
) {
    screen.set_cell_size(cell_size_query.get_current_cell_size());
    if let Some(mouse_frame) = screen.draw_snapshot(client, render_snapshot) {
        adopt_painted_mouse_frame(client, last_mouse_frame, mouse_frame);
    }
}

/// Make `mouse_frame`, the frame this terminal just painted, the frame the
/// next mouse events are placed against, after `client` drops every gesture
/// that frame ended ([`Client::drop_gestures_the_frame_ended`]).
fn adopt_painted_mouse_frame(
    client: &mut Client,
    last_mouse_frame: &mut Option<MouseFrame>,
    mouse_frame: MouseFrame,
) {
    client.drop_gestures_the_frame_ended(&mouse_frame);
    client.note_drawn_session_list(&mouse_frame);
    *last_mouse_frame = Some(mouse_frame);
}

/// Answer one mouse event read from this terminal against `mouse_frame`, the
/// frame this terminal last painted, and add everything the viewer decided to
/// `pending_mouse_actions` through [`queue_mouse_actions`]. `read_at` is when
/// the input thread read the event: a double click is judged against it.
///
/// Viewer state moves at once — the hovered pane, the gesture under way, the
/// capture a press takes — so a drag keeps tracking the pointer while earlier
/// rounds are still unanswered.
fn handle_mouse_event(
    client: &mut Client,
    mouse_frame: &MouseFrame,
    mouse_input: MouseInput,
    read_at: Instant,
    pending_mouse_actions: &mut Vec<MouseAction>,
) {
    queue_mouse_actions(
        pending_mouse_actions,
        client.handle_mouse(mouse_input, mouse_frame, read_at),
    );
}

/// Add `mouse_actions` to the pile waiting for the next write and keep the pile at
/// [`MAX_PENDING_MOUSE_ACTION_COUNT`].
///
/// A pile over the cap is folded first, which loses nothing: the fold states
/// the same movement in fewer actions. What is still over the cap after that is
/// trimmed by dropping the oldest scrolls, which move this viewer's own view of
/// a pane and nothing else, so an overrun costs scrollback distance on the
/// oldest wheel ticks of the burst.
///
/// Nothing else is ever dropped. A [`MouseAction::Forward`] is one report the
/// pane's program must see, and [`MouseAction::AlternateScrollArrows`] is arrow keys
/// that program reads; a [`MouseAction::Command`] runs once, a
/// [`MouseAction::Resize`] states a border's whole distance from its drag
/// anchor, and a [`MouseAction::MoveFloatingPane`] is the move a drawn draft
/// waits for. A pile holding no scrolls stays over the cap.
fn queue_mouse_actions(
    pending_mouse_actions: &mut Vec<MouseAction>,
    mouse_actions: Vec<MouseAction>,
) {
    pending_mouse_actions.extend(mouse_actions);
    if pending_mouse_actions.len() <= MAX_PENDING_MOUSE_ACTION_COUNT {
        return;
    }
    *pending_mouse_actions = coalesce_mouse_actions(take(pending_mouse_actions));
    let mut excess_scroll_action_count = pending_mouse_actions
        .len()
        .saturating_sub(MAX_PENDING_MOUSE_ACTION_COUNT);
    pending_mouse_actions.retain(|mouse_action| {
        let should_drop_scroll =
            excess_scroll_action_count > 0 && matches!(mouse_action, MouseAction::Scroll { .. });
        excess_scroll_action_count -= usize::from(should_drop_scroll);
        !should_drop_scroll
    });
}

/// Take in what the session did with one round of mouse actions. An answer
/// releases nothing — it only reconciles this viewer's state with what the
/// session did.
///
/// Every answer says which gesture it belongs to on its own: a `Scrolled` names
/// its pane and a `Resized` names its pane, side and step. Answers are therefore
/// applied whatever order they arrive in, and an answer for a gesture that has
/// since ended changes nothing.
///
/// A wheel tick's `Scrolled` is applied too and does nothing: `Client`'s
/// `selection_scroll_origin_row_index` is written only
/// by `Client::expire_mouse_scroll`, so only a scroll the edge timer asked for
/// finds anything there.
///
/// A `Resized` does three things for the border it names. It moves that border's
/// drag anchor over the cells the session took — an answer for a border the
/// viewer has since let go of leaves the drag alone, which
/// `Client::note_resize_applied` checks. It re-bases the buffered moves for that
/// same border, which were measured from the anchor this answer advances, so the
/// cells the session already took come off them. And it forgets the
/// [`SentBorderMove`] the round recorded, so those cells stop coming off the
/// next move for that border.
fn apply_mouse_answers(
    client: &mut Client,
    mouse_frame: &MouseFrame,
    sent_border_moves: &mut Vec<SentBorderMove>,
    request_id: u64,
    mouse_answers: Vec<MouseAnswer>,
    pending_mouse_actions: &mut Vec<MouseAction>,
) {
    for mouse_answer in mouse_answers {
        match mouse_answer {
            MouseAnswer::Scrolled {
                pane_id,
                top_row_number: reported_top_row_index,
            } => {
                queue_mouse_actions(
                    pending_mouse_actions,
                    client.note_scroll_applied(pane_id, reported_top_row_index, mouse_frame),
                );
            }
            MouseAnswer::Resized {
                pane_id,
                border_side,
                resize_step,
                applied_cell_count,
            } => {
                client.note_resize_applied(pane_id, border_side, resize_step, applied_cell_count);
                rebase_border_moves(
                    pending_mouse_actions,
                    pane_id,
                    border_side,
                    resize_step,
                    applied_cell_count,
                );
                // The oldest match is the one this answer reports: the session
                // answers a round's moves in the order they were written.
                if let Some(sent_border_move_index) =
                    sent_border_moves.iter().position(|sent_border_move| {
                        sent_border_move.request_id == request_id
                            && sent_border_move.pane_id == pane_id
                            && sent_border_move.border_side == border_side
                    })
                {
                    sent_border_moves.remove(sent_border_move_index);
                }
            }
        }
    }
}

/// Take the cells the session just applied off every buffered border move for
/// `pane_id`'s `border_side`.
///
/// A buffered move names the whole distance from the drag anchor to the pointer
/// position it was decided at, and the answered move applied `applied_cell_count`
/// cells of that same distance in the direction `resize_step` names. What is
/// left to ask for is each buffered move's own signed distance minus
/// `resize_step * applied_cell_count`,
/// which is zero when the session already went the whole way and flips sign when
/// the pointer crossed back past the border.
///
/// A drag that buffered 4 cells down while a round of 3 cells down was out is
/// left asking for 1. A buffered move for any other pane or side is left as it
/// is: it measures from its own anchor, which this answer did not move.
fn rebase_border_moves(
    pending_mouse_actions: &mut [MouseAction],
    pane_id: PaneId,
    border_side: Direction,
    resize_step: i16,
    applied_cell_count: u16,
) {
    let applied_cell_delta = i32::from(resize_step) * i32::from(applied_cell_count);
    for mouse_action in pending_mouse_actions {
        let MouseAction::Resize {
            pane_id: moved_pane_id,
            border_side: moved_border_side,
            resize_step: pending_resize_step,
            requested_cell_count,
        } = mouse_action
        else {
            continue;
        };
        if *moved_pane_id != pane_id || *moved_border_side != border_side {
            continue;
        }
        let remaining_cell_delta =
            i32::from(*pending_resize_step) * i32::from(*requested_cell_count) - applied_cell_delta;
        *pending_resize_step = if remaining_cell_delta < 0 { -1 } else { 1 };
        *requested_cell_count =
            u16::try_from(remaining_cell_delta.unsigned_abs()).unwrap_or(u16::MAX);
    }
}

/// Hand the pile to the writer thread, whatever else is already out there. The
/// one place anything mouse-shaped is sent.
///
/// Nothing is waited for and nothing is timed: the pile is only ever what the
/// mouse events of one pass decided since the pass last wrote, at its start or
/// before the request of another input
/// ([`handle_terminal_input_event`]), so a link fast enough to keep the loop
/// level sends the single action that woke it and folds nothing.
///
/// A border move names the whole distance from its drag anchor, so the cells the
/// moves already on the wire asked for come off it here, and so do the cells
/// this round's own earlier moves for that same border ask for: the session
/// travels every move in a round, one after another. Each move that survives
/// that is recorded in `sent_border_moves` under the `request_id` it went out with. A move
/// left with no cells to travel is dropped after the fold: the fold sees it
/// and keeps it as the newest of the border's moves.
///
/// A Ctrl+click that waits for its link ([`pane_link_click`]) stops waiting:
/// its actions are in the pile.
fn flush_mouse_round(
    uplink: &mut Uplink,
    sent_border_moves: &mut Vec<SentBorderMove>,
    pending_mouse_actions: &mut Vec<MouseAction>,
) {
    uplink.waiting_link_click = None;
    if pending_mouse_actions.is_empty() {
        return;
    }
    let mut mouse_round = coalesce_mouse_actions(take(pending_mouse_actions));
    let mut resize_moves: Vec<(PaneId, Direction, i32)> = Vec::new();
    for mouse_action in &mut mouse_round {
        if let MouseAction::Resize {
            pane_id,
            border_side,
            resize_step,
            requested_cell_count,
        } = mouse_action
        {
            let current_round_cell_delta: i32 = resize_moves
                .iter()
                .filter(|(moved_pane_id, moved_border_side, _)| {
                    *moved_pane_id == *pane_id && *moved_border_side == *border_side
                })
                .map(|(_, _, requested_cell_delta)| requested_cell_delta)
                .sum();
            let remaining_cell_delta = i32::from(*resize_step) * i32::from(*requested_cell_count)
                - compute_sent_border_cell_delta(sent_border_moves, *pane_id, *border_side)
                - current_round_cell_delta;
            *resize_step = if remaining_cell_delta < 0 { -1 } else { 1 };
            *requested_cell_count =
                u16::try_from(remaining_cell_delta.unsigned_abs()).unwrap_or(u16::MAX);
            if *requested_cell_count != 0 {
                resize_moves.push((
                    *pane_id,
                    *border_side,
                    i32::from(*resize_step) * i32::from(*requested_cell_count),
                ));
            }
        }
    }
    mouse_round.retain(|mouse_action| {
        !matches!(
            mouse_action,
            MouseAction::Resize {
                requested_cell_count: 0,
                ..
            }
        )
    });
    let Some(request_id) = send_mouse_round(uplink, mouse_round) else {
        return;
    };
    sent_border_moves.extend(resize_moves.into_iter().map(
        |(pane_id, border_side, requested_cell_delta)| SentBorderMove {
            request_id,
            pane_id,
            border_side,
            requested_cell_delta,
        },
    ));
    // Past `MAX_PENDING_MOUSE_ACTION_COUNT` entries, the oldest go. A forgotten
    // move leaves its cells counted as never asked, so the next move for that
    // border asks for them again.
    if sent_border_moves.len() > MAX_PENDING_MOUSE_ACTION_COUNT {
        sent_border_moves.drain(..sent_border_moves.len() - MAX_PENDING_MOUSE_ACTION_COUNT);
    }
}

/// The signed cells every written-and-unanswered move for `pane_id`'s `border_side` has
/// already asked for, positive to grow the pane.
///
/// Two unanswered moves that each grow the pane by 3 cells come to 6, so a
/// third move naming 7 cells of travel from the drag anchor asks for 1.
fn compute_sent_border_cell_delta(
    sent_border_moves: &[SentBorderMove],
    pane_id: PaneId,
    border_side: Direction,
) -> i32 {
    sent_border_moves
        .iter()
        .filter(|sent_border_move| {
            sent_border_move.pane_id == pane_id && sent_border_move.border_side == border_side
        })
        .map(|sent_border_move| sent_border_move.requested_cell_delta)
        .sum()
}

/// Send `mouse_actions` as one request and give back the `request_id` it went out
/// under, or `None` for an empty list, which is written as nothing at all.
///
/// One round, one id, one answer: the whole list travels as a single
/// [`IpcRequestKind::Mouse`], which the session answers exactly once.
fn send_mouse_round(uplink: &mut Uplink, mouse_actions: Vec<MouseAction>) -> Option<u64> {
    if mouse_actions.is_empty() {
        return None;
    }
    let mouse_round: Vec<WireMouseAction> = mouse_actions
        .into_iter()
        .map(convert_mouse_action_to_wire)
        .collect();
    Some(uplink.send_request(IpcRequestKind::Mouse(mouse_round)))
}

/// The wire spelling of one action the viewer decided, variant for variant.
fn convert_mouse_action_to_wire(mouse_action: MouseAction) -> WireMouseAction {
    match mouse_action {
        MouseAction::Scroll {
            pane_id,
            is_scrolling_up,
            scroll_line_count,
        } => WireMouseAction::Scroll {
            pane_id,
            is_scrolling_up,
            scroll_line_count,
        },
        MouseAction::Forward {
            pane_id,
            mouse_kind,
            modifier_flags,
            pane_local_cell,
        } => WireMouseAction::Forward {
            pane_id,
            mouse_kind,
            modifier_flags,
            pane_local_cell,
        },
        MouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up,
            arrow_count,
        } => WireMouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up,
            arrow_count,
        },
        MouseAction::Resize {
            pane_id,
            border_side,
            resize_step,
            requested_cell_count,
        } => WireMouseAction::Resize {
            pane_id,
            border_side,
            resize_step,
            requested_cell_count,
        },
        MouseAction::Command(command) => WireMouseAction::Command(command),
        MouseAction::MoveFloatingPane {
            command_id,
            command_args,
        } => WireMouseAction::MoveFloatingPane {
            command_id,
            command_args,
        },
    }
}

/// Fold a pile of actions into the shortest run that means the same thing.
///
/// Only neighbors fold, so an action of another kind between two foldable ones
/// keeps them apart: a scroll, a forward, then a scroll stays three actions.
///
/// - Two scrolls over one pane in one direction become one scroll of the summed
///   `scroll_line_count`: the session moves the view by a count, so two counts are their
///   sum.
/// - Two alternate-scroll runs over one pane in one direction become one run of
///   the summed `arrow_count`: the pane's program receives arrow keys, so two runs are
///   the same keys back to back.
/// - Two selection changes for one pane keep the newer: each carries the whole
///   highlight — kind, anchor and cursor — so the newer states all of it.
/// - Two border moves for one pane and side keep the newer: every buffered move
///   carries the full distance from the drag anchor to the pointer it was
///   decided at — an answer that advances the anchor re-bases the older ones in
///   [`rebase_border_moves`] — so they all measure from one place and the newest
///   is the whole move. A border move also folds past the move just before it
///   when that move is for the same pane's border on the other axis, as a
///   corner drag writes them: `Right`, `Down`, `Right`, `Down` becomes the newer
///   `Right` and the newer `Down`.
/// - A forward always pushes: each report is a separate event the pane's program
///   must see.
fn coalesce_mouse_actions(mouse_actions: Vec<MouseAction>) -> Vec<MouseAction> {
    let mut folded_mouse_actions: Vec<MouseAction> = Vec::with_capacity(mouse_actions.len());
    for mouse_action in mouse_actions {
        let unfolded_mouse_action = match folded_mouse_actions.as_mut_slice() {
            [.., earlier_mouse_action, tail_mouse_action]
                if is_other_axis_border_move(tail_mouse_action, &mouse_action) =>
            {
                fold_mouse_action(earlier_mouse_action, mouse_action)
            }
            [.., tail_mouse_action] => fold_mouse_action(tail_mouse_action, mouse_action),
            [] => Some(mouse_action),
        };
        if let Some(mouse_action) = unfolded_mouse_action {
            folded_mouse_actions.push(mouse_action);
        }
    }
    folded_mouse_actions
}

/// Whether `held_mouse_action` and `next_mouse_action` are border moves of one
/// pane on different axes: a `Right` move and a `Down` move of one pane are,
/// and a `Right` move and a `Left` move of one pane are not.
fn is_other_axis_border_move(
    held_mouse_action: &MouseAction,
    next_mouse_action: &MouseAction,
) -> bool {
    match (held_mouse_action, next_mouse_action) {
        (
            MouseAction::Resize {
                pane_id,
                border_side,
                ..
            },
            MouseAction::Resize {
                pane_id: next_pane_id,
                border_side: next_border_side,
                ..
            },
        ) => {
            pane_id == next_pane_id
                && matches!(border_side, Direction::Left | Direction::Right)
                    != matches!(next_border_side, Direction::Left | Direction::Right)
        }
        _ => false,
    }
}

/// Fold `next_mouse_action` into `tail_mouse_action` when the two state one
/// movement twice, and give back `next_mouse_action` when they do not.
fn fold_mouse_action(
    tail_mouse_action: &mut MouseAction,
    next_mouse_action: MouseAction,
) -> Option<MouseAction> {
    match (tail_mouse_action, next_mouse_action) {
        (
            MouseAction::Scroll {
                pane_id,
                is_scrolling_up,
                scroll_line_count,
            },
            MouseAction::Scroll {
                pane_id: next_pane_id,
                is_scrolling_up: next_is_scrolling_up,
                scroll_line_count: next_scroll_line_count,
            },
        ) if *pane_id == next_pane_id && *is_scrolling_up == next_is_scrolling_up => {
            *scroll_line_count += next_scroll_line_count;
            None
        }
        (
            MouseAction::AlternateScrollArrows {
                pane_id,
                is_scrolling_up,
                arrow_count,
            },
            MouseAction::AlternateScrollArrows {
                pane_id: next_pane_id,
                is_scrolling_up: next_is_scrolling_up,
                arrow_count: next_arrow_count,
            },
        ) if *pane_id == next_pane_id && *is_scrolling_up == next_is_scrolling_up => {
            *arrow_count += next_arrow_count;
            None
        }
        (
            MouseAction::Resize {
                pane_id,
                border_side,
                resize_step,
                requested_cell_count,
            },
            MouseAction::Resize {
                pane_id: next_pane_id,
                border_side: next_border_side,
                resize_step: next_resize_step,
                requested_cell_count: next_requested_cell_count,
            },
        ) if *pane_id == next_pane_id && *border_side == next_border_side => {
            *resize_step = next_resize_step;
            *requested_cell_count = next_requested_cell_count;
            None
        }
        (MouseAction::Command(held_command), MouseAction::Command(newer_command))
            if matches!(
                (held_command.as_ref(), newer_command.as_ref()),
                (
                    Command::Visual(VisualCommand::SetSelection(held_selection_args)),
                    Command::Visual(VisualCommand::SetSelection(newer_selection_args)),
                ) if held_selection_args.pane_id == newer_selection_args.pane_id
            ) =>
        {
            *held_command = newer_command;
            None
        }
        (_, next_mouse_action) => Some(next_mouse_action),
    }
}

/// The sooner of two deadlines, or `None` when neither is set.
fn select_earliest_duration(
    first_duration: Option<Duration>,
    second_duration: Option<Duration>,
) -> Option<Duration> {
    [first_duration, second_duration]
        .into_iter()
        .flatten()
        .min()
}

/// Classify one frame read from the event stream. `None` keeps the loop
/// reading; `Some` ends it.
///
/// Any failure to read is the same ending: the peer closing the socket — which
/// is what a session server exiting or being killed does — surfaces as a read
/// error, and so does a read on a link to a session on another machine that
/// waits longer than `remote-link-timeout-ms`.
fn classify_session_event(
    session_event: &Result<SessionEvent, IpcError>,
) -> Option<AttachmentEnding> {
    match session_event {
        Ok(SessionEvent::Detached) => Some(AttachmentEnding::Detached),
        Ok(SessionEvent::Quit) => Some(AttachmentEnding::SessionEnded),
        Ok(SessionEvent::Restarting) => Some(AttachmentEnding::Restarting),
        Ok(_) => None,
        Err(_) => Some(AttachmentEnding::ConnectionDied),
    }
}

/// Print how the stream ended and hand back the process outcome: a broken
/// connection names the cause and how to reattach, and exits non-zero; a move
/// prints nothing.
///
/// The way back names the machine the session runs on, so a session on another
/// machine names that server rather than this one.
///
/// A restart reaches here only when the client could not come back on the
/// session's new socket. It says the session restarted, then names the same
/// way back. A restart whose new image refused this client prints `the session
/// restarted and refused this client: <refusal>`, then the same way back. On
/// this machine, a restart into a build that refused this client's protocol
/// version runs `koshi join <session id>` from the path that
/// `client_executable_watch` watches instead, through
/// [`attach_again_from_client_executable`].
///
/// A remote viewer that gave up dialing again names the cause it gave up on,
/// then `the session continues without you`, then that same way back. When the
/// cause names the build of this koshi, the viewer has a claim to come back
/// with, and `client_executable_watch` finds another program file at its path,
/// `koshi join --remote <addresses> <session id>` runs from that path instead.
/// A cause that says the session does not run
/// ([`CliError::RemoteSessionNotRunning`]) prints `The session ended while the
/// link was down.`, then the cause, and exits zero.
///
/// A viewer that pressed the quit keybinding with no link prints `left session
/// <session id> while reconnecting`, then `the session continues without you`,
/// then that same way back, and exits zero.
fn report_attachment_ending(
    home: &Home,
    ending: AttachmentEnding,
    session_id: SessionId,
    client_executable_watch: Option<&ExecutableWatch>,
) -> Result<(), CliError> {
    match ending {
        AttachmentEnding::Detached => {
            println!("Detached from session {session_id}.");
            Ok(())
        }
        AttachmentEnding::SessionEnded => {
            println!("The session ended.");
            Ok(())
        }
        // A move prints nothing: the terminal shows the next session.
        AttachmentEnding::SwitchSession(_) => Ok(()),
        AttachmentEnding::ConnectionDied => Err(CliError::Runtime {
            detail: format!(
                "The session ended unexpectedly.\n  {}",
                build_reattach_instructions(home, session_id)
            ),
        }),
        AttachmentEnding::Restarting => Err(CliError::Runtime {
            detail: format!(
                "The session restarted, and this client could not reconnect to it.\n  {}",
                build_reattach_instructions(home, session_id)
            ),
        }),
        AttachmentEnding::RestartedIntoIncompatibleBuild { rejoin_claim } => {
            attach_again_from_client_executable(
                home,
                session_id,
                "the session restarted into another koshi build",
                rejoin_claim.as_ref(),
                client_executable_watch.map(ExecutableWatch::get_executable_path),
            )
        }
        AttachmentEnding::RemoteRefusedThisBuild {
            refusal,
            rejoin_claim,
        } => match (rejoin_claim, client_executable_watch) {
            (Some(rejoin_claim), Some(client_executable_watch))
                if client_executable_watch.is_executable_file_replaced() =>
            {
                attach_again_from_client_executable(
                    home,
                    session_id,
                    "another koshi build is installed now",
                    Some(&rejoin_claim),
                    Some(client_executable_watch.get_executable_path()),
                )
            }
            _ => Err(build_link_lost_error(home, session_id, &refusal)),
        },
        AttachmentEnding::RefusedAfterRestart(refusal) => Err(CliError::Runtime {
            detail: format!(
                "The session restarted and refused this client: {refusal}.\n  {}",
                build_reattach_instructions(home, session_id)
            ),
        }),
        AttachmentEnding::LinkLost(cause) => match *cause {
            CliError::RemoteSessionNotRunning { detail } => {
                println!("The session ended while the link was down.\n  {detail}");
                Ok(())
            }
            cause => Err(build_link_lost_error(home, session_id, &cause)),
        },
        AttachmentEnding::LeftWhileReconnecting => {
            println!(
                "Left session {session_id} while reconnecting.\n  The session continues without you.\n  {}",
                build_reattach_instructions(home, session_id)
            );
            Ok(())
        }
        // This ending is logged and prints nothing. The session drops this
        // client when the connection closes behind it.
        AttachmentEnding::TerminalGone => {
            tracing::info!(%session_id, "this terminal went away; leaving the session running");
            Ok(())
        }
    }
}

/// The error of a remote viewer that lost its link and stopped dialing for
/// `cause`: the cause, `the session continues without you`, and the way back
/// from [`build_reattach_instructions`].
fn build_link_lost_error(home: &Home, session_id: SessionId, cause: &CliError) -> CliError {
    CliError::Runtime {
        detail: format!(
            "{cause}\n  The session continues without you.\n  {}",
            build_reattach_instructions(home, session_id)
        ),
    }
}

/// Run the command of [`build_attach_command`] in this terminal, after this
/// koshi build was refused. The command asks for the client `rejoin_claim`
/// names. `relaunch_reason` is the clause that says what happened, such as
/// `the session restarted into another koshi build`.
///
/// Prints `koshi: <relaunch reason>. koshi attaches to session <session id>
/// again with <path>.` on stderr first. On Unix the command
/// replaces this process's image and keeps its process id. On Windows the
/// command runs as a child in this console, and this process exits with the
/// child's exit code once the child ends, or with 1 when the child reports no
/// code.
///
/// # Errors
/// [`CliError::Runtime`] naming `relaunch_reason`, why the command did not start,
/// and the way back from [`build_reattach_instructions`]: when
/// `client_executable_path` is `None`, and when the command could not start.
fn attach_again_from_client_executable(
    home: &Home,
    session_id: SessionId,
    relaunch_reason: &str,
    rejoin_claim: Option<&RejoinClaim>,
    client_executable_path: Option<&Path>,
) -> Result<(), CliError> {
    let start_failure_reason = match client_executable_path {
        None => String::from("this client could not read the path it was started from"),
        Some(client_executable_path) => {
            eprintln!(
                "koshi: {relaunch_reason}. koshi attaches to session {session_id} again with {}.",
                client_executable_path.display()
            );
            let start_error =
                run_attach_command(client_executable_path, home, session_id, rejoin_claim);
            format!(
                "could not start {}: {start_error}",
                client_executable_path.display()
            )
        }
    };
    Err(CliError::Runtime {
        detail: format!(
            "{relaunch_reason}, and this client could not reconnect to the session: \
             {start_failure_reason}.\n  {}",
            build_reattach_instructions(home, session_id)
        ),
    })
}

/// The command that attaches to `session_id` in `home`, run from
/// `client_executable_path`: `koshi join <session id>` on this machine, and
/// `koshi join --remote <addresses> <session id>` on a server, where
/// `<addresses>` is every address the saved server is known by, separated by
/// commas. `KOSHI_REJOIN_CERTIFICATE_FINGERPRINT` holds the fingerprint of the
/// server when it is known. It runs with this process's environment minus the
/// [`IN_SESSION_MARKER_VARIABLE_NAME`](koshi_link::in_session::IN_SESSION_MARKER_VARIABLE_NAME),
/// [`REJOIN_CLIENT_ID_VARIABLE_NAME`] and [`REJOIN_TOKEN_VARIABLE_NAME`]
/// variables. A client that runs inside a pane of another session attaches to
/// `session_id` as a client, and does not move that pane's own client.
///
/// With `rejoin_claim`, the command sets `KOSHI_REJOIN_CLIENT_ID` to its
/// client id (`client-<uuid>`) and `KOSHI_REJOIN_TOKEN` to its resume token.
/// The arguments never carry the token.
fn build_attach_command(
    client_executable_path: &Path,
    home: &Home,
    session_id: SessionId,
    rejoin_claim: Option<&RejoinClaim>,
) -> std::process::Command {
    let mut attach_command = std::process::Command::new(client_executable_path);
    koshi_host::open_file_limit::restore_open_file_limit_in_child(&mut attach_command)
        .arg("join")
        .env_remove(REJOIN_CERTIFICATE_FINGERPRINT_VARIABLE_NAME);
    if let Home::Remote {
        saved_server_handle,
    } = home
    {
        attach_command.arg("--remote").arg(
            saved_server_handle
                .list_known_addresses()
                .list_addresses()
                .join(","),
        );
        if let Some(certificate_fingerprint) =
            saved_server_handle.find_known_certificate_fingerprint()
        {
            attach_command.env(
                REJOIN_CERTIFICATE_FINGERPRINT_VARIABLE_NAME,
                certificate_fingerprint,
            );
        }
    }
    attach_command
        .arg(session_id.to_string())
        .env_remove(koshi_link::in_session::IN_SESSION_MARKER_VARIABLE_NAME)
        .env_remove(REJOIN_CLIENT_ID_VARIABLE_NAME)
        .env_remove(REJOIN_TOKEN_VARIABLE_NAME);
    if let Some(rejoin_claim) = rejoin_claim {
        attach_command
            .env(
                REJOIN_CLIENT_ID_VARIABLE_NAME,
                rejoin_claim.client_id.to_string(),
            )
            .env(
                REJOIN_TOKEN_VARIABLE_NAME,
                rejoin_claim.resume_token.expose_secret(),
            );
    }
    attach_command
}

/// Replace this process's image with [`build_attach_command`]'s command, after
/// standard output is flushed. The command keeps this terminal, working
/// directory and process id, and runs with the environment
/// [`build_attach_command`] gives it. Returns only the error that kept the
/// command from starting, on the terms
/// [`exec_and_keep_ignoring_sigpipe`](koshi_link::process::exec_and_keep_ignoring_sigpipe)
/// states.
#[cfg(unix)]
fn run_attach_command(
    client_executable_path: &Path,
    home: &Home,
    session_id: SessionId,
    rejoin_claim: Option<&RejoinClaim>,
) -> io::Error {
    let _ = io::stdout().flush();
    koshi_link::process::exec_and_keep_ignoring_sigpipe(&mut build_attach_command(
        client_executable_path,
        home,
        session_id,
        rejoin_claim,
    ))
}

/// Run [`build_attach_command`]'s command as a child that shares this console,
/// after standard output is flushed, and exit this process with the child's
/// exit code once the child ends, or with 1 when the child reports no code.
/// Returns only the error that kept the child from starting.
#[cfg(windows)]
fn run_attach_command(
    client_executable_path: &Path,
    home: &Home,
    session_id: SessionId,
    rejoin_claim: Option<&RejoinClaim>,
) -> io::Error {
    let _ = io::stdout().flush();
    match build_attach_command(client_executable_path, home, session_id, rejoin_claim).status() {
        Ok(child_exit_status) => std::process::exit(child_exit_status.code().unwrap_or(1)),
        Err(spawn_error) => spawn_error,
    }
}

/// How to reach `session_id` again from where it runs: the command that shows
/// whether it still runs, and the attach command to come back on.
///
/// A session on this machine reads ``run `koshi list-sessions`; …``. Its
/// attach command names the user id of a home that holds one, such as
/// `koshi join 1001/session-<uuid>`. One on a server names that server in
/// both commands: `koshi join --remote my-box` shows that server's sessions.
/// The server is named as the saved-server store names the saved server at
/// the home's address now: its saved name, else its address. Example — a
/// server saved as `work` and renamed `lab` while the viewer was attached
/// reads `koshi join --remote lab`.
///
/// With no single saved server at its addresses, the way back names the next
/// step for each [`SavedServerAtAddressError`]:
///
/// - `NotSaved`: ``Run `koshi remote list` to find the name that server is
///   saved under now, then reattach with `koshi join --remote <server> <session
///   id>`. If it is not saved, run `koshi invite` on that machine, then `koshi
///   join --invite` on this one.``.
/// - `SavedMoreThanOnce`: ``Run `koshi remote list` to see the saved servers at
///   <addresses>, keep one of them, then reattach with `koshi join --remote
///   <first address> <session id>`. ``.
/// - `StoreUnreadable`: ``Once the saved servers can be read: run `koshi join
///   --remote <first address>` to see that server's sessions; …``, the two
///   commands a saved server gets, naming the first address.
/// - `StoreFromNewerKoshi`: ``With the newer koshi: run `koshi join --remote
///   <first address>` to see that server's sessions; …``, the same two
///   commands.
fn build_reattach_instructions(home: &Home, session_id: SessionId) -> String {
    match home {
        Home::Local { owner_user_id, .. } => format!(
            "Run `koshi list-sessions`. If session {session_id} is still listed, reattach with `koshi join {}`.",
            format_session_target(session_id, *owner_user_id)
        ),
        Home::Remote {
            saved_server_handle,
        } => {
            let known_addresses = saved_server_handle.list_known_addresses();
            let first_address = known_addresses.get_first_address();
            match saved_server_handle.refresh_saved_server() {
                Ok(saved_server) => format_remote_reattach_commands(
                    &remote_client::format_saved_server_label(&saved_server),
                    session_id,
                ),
                Err(SavedServerAtAddressError::NotSaved { .. }) => format!(
                    "Run `koshi remote list` to find the name that server is saved under now, then reattach with `koshi join --remote <server> {session_id}`. If it is not saved, run `koshi invite` on that machine, then `koshi join --invite` on this one."
                ),
                Err(SavedServerAtAddressError::SavedMoreThanOnce { .. }) => format!(
                    "Run `koshi remote list` to see the saved servers at {known_addresses}, keep one of them, then reattach with `koshi join --remote {first_address} {session_id}`."
                ),
                Err(SavedServerAtAddressError::StoreUnreadable { .. }) => format!(
                    "Once the saved servers can be read: {}",
                    format_remote_reattach_commands(first_address, session_id)
                ),
                Err(SavedServerAtAddressError::StoreFromNewerKoshi { .. }) => format!(
                    "With the newer koshi: {}",
                    format_remote_reattach_commands(first_address, session_id)
                ),
            }
        }
    }
}

/// The two commands that reach `session_id` on the server `server_label`
/// names: the one that shows that server's sessions, and the one that joins
/// the session.
///
/// Example — `lab` gives ``Run `koshi join --remote lab` to see that server's
/// sessions. If session <session id> is among them, reattach with `koshi join
/// --remote lab <session id>`. ``.
fn format_remote_reattach_commands(server_label: &str, session_id: SessionId) -> String {
    format!(
        "Run `koshi join --remote {server_label}` to see that server's sessions. If session {session_id} is among them, reattach with `koshi join --remote {server_label} {session_id}`."
    )
}
