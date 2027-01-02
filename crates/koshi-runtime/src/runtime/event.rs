//! The runtime event inbox.
//!
//! [`RuntimeEvent`] is the single typed channel the dispatcher thread drains.
//! Every asynchronous trigger the runtime must react to — a pane with child
//! output or a child exit to read, a client resize, terminal input, an IPC
//! command — arrives as one variant. The dispatcher consumes every trigger from
//! one shared `std::sync::mpsc` inbox. A pane's output and exit themselves wait
//! in that pane's [`PaneOutputQueue`].
//!
//! These are *input* triggers, distinct from the *output* facts the dispatcher
//! emits ([`koshi_core::event::Event`]): an exit taken from a
//! [`RuntimeEvent::PtyReadable`] queue is the raw notification that a child
//! died, while the emitted `PaneProcessExited` is the resulting domain fact.
//!
//! The inbox stays in-process: producers send into it directly, and
//! `RuntimeEvent` is not `Serialize`.

use koshi_core::clipboard::ClipboardTargets;
use std::num::NonZeroU64;
use std::sync::mpsc::{Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Instant, SystemTime};

use koshi_core::{
    action::ActionReference,
    attention::HeldPane,
    client::ClientOrigin,
    command::{CommandEnvelope, CommandResult, CommandSource, TiledPlacementTarget},
    discovery::SessionOverview,
    geometry::{PaneArea, Size},
    ids::{ClientId, CommandId, PaneId, SessionId, TabId},
    key::KeyInput,
    mouse::MouseInput,
    notification::{NotificationQueue, NotificationSeverity},
};
use koshi_ipc::layout::SessionLayout;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::placement::PanePlacementPreviewTarget;
use koshi_ipc::protocol::{
    ClientActionRefusal, ConnectionToken, FiredAction, IpcResult, PaintedInputView, ViewerConsent,
    WireMouseAction,
};
use koshi_ipc::transfer::{DownloadRefusal, TransferFailure, TransferId};
use koshi_layout::placement::PlacedTabLayout;

use crate::runtime::bus::WriterHandoff;
use crate::runtime::command::download_offer::{
    DownloadOfferRequest, DownloadTransferEnd, OpenedDownload, RemoteAttachment,
};
use crate::runtime::delivery_queue::DeliveryReceiver;
use crate::runtime::pty_inbox::PaneOutputQueue;

/// A trigger the dispatcher thread reacts to, drained from the runtime inbox.
///
/// One variant per runtime event source. Construction is the producer's job
/// (the per-pane PTY threads, the input reader, the IPC server); the
/// dispatcher matches on the variant to decide what to mutate and which
/// [`koshi_core::event::Event`] facts to emit.
#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    /// A pane's output queue went from empty to holding child output or the
    /// child's exit. The inbox holds at most one of these per queue.
    PtyReadable {
        /// The queue holding the pane's output and exit.
        pane_output_queue: Arc<PaneOutputQueue>,
    },
    /// A client's outer terminal changed size.
    Resize {
        /// Client whose terminal was resized.
        client_id: ClientId,
        /// The client's new size in cells, before size reconciliation.
        viewport_size: Size,
        /// The pane region the client draws the tab's panes in at the new
        /// size; `None` replaces any earlier report.
        pane_area: Option<PaneArea>,
        /// Whether the client can move its view over a pane that is larger
        /// than its content rect.
        can_pan_panes: bool,
        /// The cell dimensions measured for the new viewport, or `None` when
        /// the previous measurement must be cleared.
        cell_size: Option<koshi_core::geometry::PixelCellSize>,
    },
    /// The outer terminal of a client sent one message of the kitty
    /// drag-and-drop protocol (`OSC 72`). The viewer answers it.
    HostDragAndDrop {
        /// The client whose terminal sent the message.
        client_id: ClientId,
        /// The message.
        drag_and_drop_message: koshi_input::host::DragAndDropMessage,
    },
    /// A client measured the pixel dimensions of one terminal cell.
    CellSize {
        /// The client that supplied the measurement.
        client_id: ClientId,
        /// The nonzero pixel dimensions of one cell.
        cell_size: koshi_core::geometry::PixelCellSize,
    },
    /// A client left, stopping its view of whatever tab it held.
    ClientDetached {
        /// The departing client.
        client_id: ClientId,
        /// When the producer saw the connection end. The handler reads this
        /// value, not the clock.
        detached_at: SystemTime,
        /// Whether the connection carrying this client reached its event
        /// stream. `false` from the attach reply failing to write, which hands
        /// the client no token: the view it was looking at is filed under the
        /// token its attach presented when that token still stands for it, and
        /// dropped otherwise.
        is_streamed: bool,
        /// Whether the client may attach again: the `is_returning` of the
        /// `Leaving` request that ended the connection. With no such request,
        /// it is `true` for a connection from another machine. For a
        /// connection on this machine, it is `true` when the connection ended
        /// before its first request after an `Attach` that named
        /// `resume_client_id`, and `false` otherwise. `true` removes the client
        /// with no `auto-close-session` quit. `false` lets `auto-close-session`
        /// end a session the client leaves with no client.
        is_returning: bool,
        /// Whether the client's `Leaving` request ended the connection.
        /// `false` for a connection that ended with no `Leaving`: a read that
        /// failed, as when the client's process stopped, an access setting
        /// withdrawn, a request the connection does not take, or an attach
        /// reply that could not be written. With `is_returning` `false`, `true`
        /// posts the leave notice `left` and `false` posts `disconnected`.
        has_sent_leaving: bool,
    },
    /// The viewer of `client_id` said that it read its attach answer: its
    /// connection sent `AttachAnswerReceived`.
    ClientAttachAnswerReceived {
        /// The client whose viewer holds its attach answer.
        client_id: ClientId,
    },
    /// A read of `koshi.kdl`, made after the file changed, that differs from
    /// the read before it. The server applies it as
    /// [`Server::apply_app_config_reading`](crate::server::Server::apply_app_config_reading)
    /// states.
    AppConfigFileRead {
        /// What the read gave, boxed.
        app_config_reading:
            Box<koshi_config::layer::ConfigFileReading<koshi_config::layer::PartialKoshiConfig>>,
        /// The warnings of the read that the read before it did not give, in
        /// file order.
        new_config_warnings: Vec<String>,
    },
    /// Post one notification from koshi in the session `session_id`, as
    /// [`Server::post_session_notification`](crate::server::Server::post_session_notification)
    /// states.
    PostSessionNotification {
        /// The session whose clients see the notification.
        session_id: SessionId,
        /// How serious the notification is.
        severity: NotificationSeverity,
        /// What the notification says.
        text: String,
    },
    /// A request to stop the event loop and shut the process down. Produced
    /// when reading a client's outer terminal fails, which is that terminal
    /// reaching end of stream. An explicit quit travels through
    /// [`Command::KillSession`](koshi_core::command::Command::KillSession)
    /// instead.
    Quit,
    /// One decoded outer-terminal key awaiting keybinding resolution.
    ///
    /// Carries everything the terminal reported, including the key kinds and
    /// fields no chord can hold. The viewer projects it to a chord for the
    /// keymap lookup, and a key that projects to no chord resolves nothing.
    KeyInput {
        /// Client whose terminal produced the key.
        client_id: ClientId,
        /// The complete key event the client's terminal reported.
        key_input: KeyInput,
    },
    /// One input that an attached client's connection brought: a
    /// `ClientKeyboard`, `ClientPaste` or `ClientMouse` of that client, or an
    /// `Ipc` command its key or mouse built. The server handles
    /// `input_event` when it takes the input (`Server::take_client_input`), and
    /// drops it otherwise.
    ClientInput {
        /// The client whose connection brought the input.
        client_id: ClientId,
        /// The number of the request that carried the input.
        request_id: u64,
        /// When the person typed the input, on this machine's uptime clock, or
        /// `None` when the request names no time.
        typed_at: Option<MachineUptime>,
        /// The input.
        input_event: Box<RuntimeEvent>,
    },
    /// An attached client answered a refusal of its input: its connection sent
    /// `AcceptInputAfterRefusal`.
    ClientAcceptedInputRefusal {
        /// The client that answered.
        client_id: ClientId,
        /// The refusal count the client read.
        input_refusal_count: u64,
    },
    /// The keyboard events an attached client sent for the pane it is typing
    /// into, from one read of its terminal: its keymap bound nothing to each
    /// event, or no chord could name it.
    ///
    /// Each event carries every field the client's terminal reported, a
    /// release and a key no keybinding can name included.
    ClientKeyboard {
        /// Client whose keymap left the events unbound.
        client_id: ClientId,
        /// The keyboard events the client read from its terminal, oldest
        /// first.
        key_inputs: Vec<KeyInput>,
        /// The `input_pane_moved_by_others_count` of the newest frame the
        /// client wrote to its terminal before it read the input's first byte.
        painted_input_pane_moved_by_others_count: u64,
    },
    /// One round of mouse actions an attached client's viewer decided for one
    /// host mouse event, in the order the session must run them.
    ///
    /// The round is answered exactly once, on the client's own event queue,
    /// and the answer carries `request_id` back.
    ClientMouse {
        /// Client whose viewer decided the round.
        client_id: ClientId,
        /// The `request_id` the round arrived under, repeated in its answer.
        request_id: u64,
        /// What to run, in order. An empty round is answered like any other.
        mouse_actions: Vec<WireMouseAction>,
        /// The client's one-based number for this round, if numbered.
        input_sequence: Option<NonZeroU64>,
    },
    /// One decoded outer-terminal mouse event awaiting the viewer's answer.
    /// Carries the event alone: which pane it lands on, which gesture it
    /// continues, and what it means are all read from the frame the viewer
    /// painted.
    ///
    /// It travels the same inbox as [`KeyInput`](Self::KeyInput): the two arrive
    /// in the order the user produced them. Toggling mouse-select and then
    /// pressing is answered in that order.
    MouseInput {
        /// Client whose terminal produced the mouse event.
        client_id: ClientId,
        /// The decoded event: kind, cell position, and modifiers.
        mouse_input: MouseInput,
    },
    /// The outer terminal reported a change of its keyboard focus while this
    /// client was attached: `CSI I` or `CSI O` in the viewer, and the
    /// client's `TerminalFocus` request in the session
    /// (`Server::handle_terminal_focus_change`).
    OuterTerminalFocusChanged {
        /// Client whose outer terminal reported its focus.
        client_id: ClientId,
        /// Whether the outer terminal has keyboard focus: `true` for `CSI I`,
        /// `false` for `CSI O`.
        is_terminal_focused: bool,
    },
    /// Text the client's outer terminal pasted — the OS paste key pressed in
    /// the terminal koshi runs in, delivered whole. No character of it fires a
    /// keybinding. The viewer reads it and sends it to the session as a
    /// `Paste` request, which arrives as [`ClientPaste`](Self::ClientPaste).
    /// The session drops a `HostPaste` that reaches it.
    HostPaste {
        /// Client whose terminal pasted.
        client_id: ClientId,
        /// The pasted text, exactly as the outer terminal delivered it.
        pasted_text: String,
    },
    /// Text an attached client's viewer read as one paste from its terminal,
    /// for the pane it is typing into. No character of it fires a keybinding.
    ClientPaste {
        /// Client whose terminal pasted.
        client_id: ClientId,
        /// The pasted text, exactly as the outer terminal delivered it.
        pasted_text: String,
        /// The `input_pane_moved_by_others_count` of the newest frame the
        /// client wrote to its terminal before it read the input's first byte.
        painted_input_pane_moved_by_others_count: u64,
        /// The client's one-based number for this paste, if numbered.
        input_sequence: Option<NonZeroU64>,
    },
    /// A command delivered over the IPC socket, from external or in-session
    /// CLI. Carries the reply sender the connection thread waits on: the
    /// dispatcher sends the command's result into it, and the connection
    /// thread writes that result back over the socket.
    Ipc {
        /// The command as it arrived over the socket.
        command_envelope: Box<CommandEnvelope>,
        /// The action the attached client's key fired to build the command,
        /// with the move count of the frame the key was typed against, as its
        /// request named them, or `None`.
        fired_action: Option<FiredAction>,
        /// Where the dispatcher sends the command's result.
        response_sender: Sender<CommandResult>,
    },
    /// A viewer-local action to run in one attached client, delivered over the
    /// IPC socket by `koshi actions run`
    /// ([`IpcRequestKind::RunClientAction`](koshi_ipc::protocol::IpcRequestKind::RunClientAction)).
    /// The dispatcher sends the answer into `response_sender` once the client
    /// answered, or at once when the request cannot reach it: a
    /// [`IpcResult::CommandResult`] for `command_id`, or the
    /// [`IpcErrorCode::Restarting`](koshi_ipc::protocol::IpcErrorCode::Restarting)
    /// refusal of a request that arrives after the session told its clients
    /// it restarts.
    IpcClientAction {
        /// The id the answer names.
        command_id: CommandId,
        /// Who asks, as the connection stamped it.
        command_source: CommandSource,
        /// The action to run.
        action_reference: ActionReference,
        /// Where the dispatcher sends the answer.
        response_sender: Sender<IpcResult>,
    },
    /// A `koshi download` connection offers files to one attached terminal
    /// ([`IpcRequestKind::OfferDownload`](koshi_ipc::protocol::IpcRequestKind::OfferDownload)).
    /// The dispatcher answers into its `caller`
    /// (`Server::offer_download`).
    IpcOfferDownload {
        /// The offer, with where its answer and updates go.
        download_offer_request: Box<DownloadOfferRequest>,
    },
    /// The `koshi download` connection bound to the offer `download_id`
    /// under `offer_binding_id` ended.
    IpcWithdrawDownloadOffer {
        /// The id of the offer.
        download_id: TransferId,
        /// The number the connection drew for its binding.
        offer_binding_id: u64,
    },
    /// An attached client declined the offer `download_id`
    /// ([`IpcRequestKind::DeclineDownload`](koshi_ipc::protocol::IpcRequestKind::DeclineDownload)).
    ClientDeclineDownload {
        /// The client whose connection carried the decline.
        client_id: ClientId,
        /// The id of the offer.
        download_id: TransferId,
        /// Why the client cannot receive the offer, or `None` when the
        /// person declined it.
        receive_failure: Option<TransferFailure>,
    },
    /// A transfer connection opens the offer `download_id`
    /// ([`IpcRequestKind::OpenDownload`](koshi_ipc::protocol::IpcRequestKind::OpenDownload)).
    IpcOpenDownload {
        /// The id of the offer.
        download_id: TransferId,
        /// The transfer ticket the connection's Hello carried.
        transfer_ticket: ConnectionToken,
        /// The number the session's IPC server filed the connection under.
        connection_number: u64,
        /// Where the dispatcher sends what the connection sends, or why it
        /// sends nothing.
        response_sender: Sender<Result<OpenedDownload, DownloadRefusal>>,
    },
    /// The transfer connection that sent the bytes of the offer
    /// `download_id` stopped sending.
    IpcDownloadTransferEnded {
        /// The id of the offer.
        download_id: TransferId,
        /// The number the session's IPC server filed the connection under.
        connection_number: u64,
        /// How the sending ended.
        download_transfer_end: DownloadTransferEnd,
    },
    /// An attached client's answer to the viewer action request numbered
    /// `client_action_request_id`
    /// ([`IpcRequestKind::ClientActionAnswer`](koshi_ipc::protocol::IpcRequestKind::ClientActionAnswer)).
    ClientActionAnswer {
        /// The client whose connection carried the answer.
        client_id: ClientId,
        /// The number the request carried.
        client_action_request_id: u64,
        /// `None` when the client ran the action.
        refusal: Option<ClientActionRefusal>,
    },
    /// A `koshi forward` command asks the receiving terminal of one
    /// pane to start a forward
    /// ([`IpcRequestKind::StartForward`](koshi_ipc::protocol::IpcRequestKind::StartForward)).
    /// The dispatcher answers into its `caller`
    /// (`Server::start_forward_on_receiving_client`).
    IpcForwardStart {
        /// The pane the forward is started for.
        pane_id: PaneId,
        /// Which machine listens.
        direction: koshi_ipc::forward_stream::ForwardDirection,
        /// The listen end to start.
        listen_end: koshi_ipc::forward_stream::ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd,
        /// The pane command that waits for the answer.
        caller: ViewerRequestCaller,
    },
    /// An attached client's answer to the forward start numbered
    /// `forward_start_request_id`
    /// ([`IpcRequestKind::ForwardStartAnswer`](koshi_ipc::protocol::IpcRequestKind::ForwardStartAnswer)).
    ForwardStartAnswer {
        /// The client whose connection carried the answer.
        client_id: ClientId,
        /// The number the start carried.
        forward_start_request_id: u64,
        /// What the terminal settled on.
        outcome: koshi_ipc::protocol::ForwardStartOutcome,
    },
    /// A pane command asks the receiving terminal of one pane to open viewer
    /// targets (`IpcRequestKind::OpenOnViewer`). The dispatcher answers into
    /// the request's `caller`.
    IpcOpenOnViewer {
        /// The origin of the connection that sent the request.
        caller_origin: ClientOrigin,
        /// The pane the request came from.
        pane_id: PaneId,
        /// The receiving terminal the caller named, when it named one.
        receiving_client_id: Option<ClientId>,
        /// The ordered targets to open.
        targets: Vec<koshi_ipc::protocol::ViewerOpenTarget>,
        /// How the viewer opens them.
        options: koshi_ipc::protocol::ViewerOpenOptions,
        /// The pane command that waits for the answer.
        caller: ViewerRequestCaller,
    },
    /// An attached client's answer to the open request numbered
    /// `open_on_viewer_request_id`.
    OpenOnViewerAnswer {
        /// The client whose connection carried the answer.
        client_id: ClientId,
        /// The number the request carried.
        open_on_viewer_request_id: u64,
        /// What the viewer settled on.
        outcome: koshi_ipc::protocol::ViewerOpenOutcome,
    },
    /// A pane command asks the receiving terminal of one pane to read its
    /// clipboard (`IpcRequestKind::ClipboardRead`). The dispatcher answers into
    /// the request's `caller`.
    IpcClipboardRead {
        /// The origin of the connection that sent the request.
        caller_origin: ClientOrigin,
        /// The pane the request came from.
        pane_id: PaneId,
        /// The receiving terminal the caller named, when it named one.
        receiving_client_id: Option<ClientId>,
        /// The OSC 52 clipboard targets the pane requests.
        clipboard_targets: ClipboardTargets,
        /// Whether the caller is a clipboard read stand-in that prints the
        /// kept text when the receiving terminal refuses or cannot receive.
        is_read_stand_in: bool,
        /// The pane command that waits for the answer.
        caller: ViewerRequestCaller,
    },
    /// The caller of a forward start, a viewer open or a clipboard read closed
    /// its connection: the request it made waits for no answer.
    IpcViewerRequestCallerLeft {
        /// The number the session's IPC server filed the caller's connection
        /// under.
        connection_number: u64,
    },
    /// An attached client's answer to the clipboard read numbered
    /// `clipboard_read_request_id`.
    ClipboardReadAnswer {
        /// The client whose connection carried the answer.
        client_id: ClientId,
        /// The number the request carried.
        clipboard_read_request_id: u64,
        /// What the viewer settled on.
        outcome: koshi_ipc::protocol::ClipboardReadOutcome,
    },
    /// An attached client asks what link is at one cell of a pane
    /// (`IpcRequestKind::FindPaneLink`). The answer goes to that client as
    /// one `Delivery::PaneLinkFound`.
    FindPaneLink {
        /// The client whose connection carried the request.
        client_id: ClientId,
        /// The `request_id` the answer carries.
        request_id: u64,
        /// The pane to inspect.
        pane_id: PaneId,
        /// The absolute row of the cell.
        line_index: u64,
        /// The zero-based column of the cell.
        column_index: u16,
    },
    /// The thread that looked for a linked file ended.
    PaneLinkFileCheckFinished {
        /// The client whose request the check serves.
        client_id: ClientId,
        /// The `request_id` the answer carries.
        request_id: u64,
        /// The number of the check.
        file_check_number: u64,
        /// The answer.
        pane_link: koshi_ipc::protocol::PaneLink,
    },
    /// One finished pane listening-port scan from the scan thread:
    /// what it found, or the error naming the table that did not read.
    ListeningPortScanFinished {
        /// What the scan settled.
        scan_result: Result<
            crate::runtime::command::port_detection::PaneListeningPortScanResult,
            koshi_host::socket_table::ListeningPortScanError,
        >,
    },
    /// A `koshi forward open <pane>` asks which TCP ports the processes
    /// under one pane listen on
    /// ([`IpcRequestKind::ListPaneListeningPorts`](koshi_ipc::protocol::IpcRequestKind::ListPaneListeningPorts)).
    /// The dispatcher answers into `response_sender`
    /// (`Server::list_pane_listening_ports`).
    IpcListPaneListeningPorts {
        /// The pane to ask about.
        pane_id: PaneId,
        /// Where the dispatcher sends the answer.
        response_sender: Sender<IpcResult>,
    },
    /// An attach request delivered over the IPC socket: the caller asks to
    /// join the running session as a viewing client. Carries the reply sender
    /// the connection thread waits on; the dispatcher registers the client and
    /// its event subscription in one turn and answers with
    /// [`AttachAccepted`], or with `None` when no session is running.
    IpcAttach {
        /// The client record the caller asks to come back as, after the
        /// session replaced its own process image. The dispatcher hands that
        /// record back when the swap carried it and no attach has claimed it
        /// since, the tab that record was viewing still exists, and
        /// `resume_token` stands for that record
        /// ([`SavedViewStore::find_client_id_by_resume_token`](crate::runtime::saved_view::SavedViewStore::find_client_id_by_resume_token)),
        /// and mints a fresh client otherwise.
        resume_client_id: Option<ClientId>,
        /// The token the caller's last attach minted, presented to get that
        /// attach's view back
        /// ([`SavedView`](crate::runtime::saved_view::SavedView)), and to
        /// prove a `resume_client_id` claim. The dispatcher hands that view
        /// back when it still holds one under this token, and mints a fresh
        /// view otherwise. Absent on a first attach.
        resume_token: Option<ConnectionToken>,
        /// The caller's terminal size in cells, recorded as the client's
        /// viewport.
        viewport_size: Size,
        /// The pane region the client reported, recorded on its record.
        pane_area: Option<PaneArea>,
        /// Whether the client can move its view over a pane that is larger
        /// than its content rect.
        can_pan_panes: bool,
        /// The cell dimensions measured before this attach, if available.
        cell_size: Option<koshi_core::geometry::PixelCellSize>,
        /// Whether the caller's terminal paints native images: Kitty, iTerm2
        /// or Sixel output.
        supports_native_images: bool,
        /// When the producer received the request. The handler reads this
        /// value, not the clock.
        attached_at: SystemTime,
        /// Where the connection carrying this attach came from
        /// ([`Handshake::get_client_origin`](koshi_ipc::handshake::Handshake::get_client_origin)).
        /// The client is minted with it as its origin, and a client the
        /// attach takes back gets it as its origin.
        client_origin: ClientOrigin,
        /// The grant identity the connection's Hello carried for a caller on
        /// another machine
        /// ([`Handshake::get_granted_identity`](koshi_ipc::handshake::Handshake::get_granted_identity)),
        /// or `None`. A freshly minted client takes its label from it
        /// ([`resolve_client_label`](koshi_core::client::resolve_client_label)).
        granted_identity: Option<String>,
        /// What the connection's Hello said about a caller on another machine
        /// ([`RemoteCaller`](koshi_ipc::protocol::RemoteCaller)): its transfer
        /// ticket and its grant, or `None` for a caller on this machine. The
        /// dispatcher files it under the client it mints or takes back, until
        /// that client's record is removed (`Server::file_remote_attachment`).
        remote_attachment: Option<RemoteAttachment>,
        /// The most frames a second the session sends this client, from `30`
        /// to `120`: the client's subscription gets a frame at most once per
        /// [`compute_frame_interval`](koshi_core::constant::compute_frame_interval)
        /// of it.
        max_frames_per_second: u16,
        /// The placement target the client previews from its first frame on
        /// (`Server::set_pane_placement_preview`), or `None`.
        placement_preview_target: Option<PanePlacementPreviewTarget>,
        /// The input fields of the newest frame the caller painted on an
        /// earlier connection, or `None` on a first attach. They start the
        /// client's input counts (`Server::subscribe`).
        painted_input_view: Option<PaintedInputView>,
        /// Whether the caller keeps its keys in one of its local input modes
        /// as it attaches (`Server::set_viewer_local_input_mode`).
        is_viewer_local_input_mode_on: bool,
        /// What the caller lets the session do on its machine, as it attaches.
        viewer_consent: ViewerConsent,
        /// Where the dispatcher sends what it minted.
        response_sender: Sender<Option<AttachAccepted>>,
    },
    /// A discovery request delivered over the IPC socket: the caller asks
    /// this process to describe its session. Carries the reply sender the
    /// connection thread waits on; the dispatcher answers with the overview
    /// built from live state, or `None` when no session is running.
    IpcDiscovery {
        /// Where the dispatcher sends the overview.
        response_sender: Sender<Option<SessionOverview>>,
    },
    /// A layout request delivered over the IPC socket: the caller asks this
    /// process to describe how its session arranges panes. Carries the reply
    /// sender the connection thread waits on; the dispatcher answers with the
    /// layout built from live state, or `None` when no session is running.
    IpcLayout {
        /// The one tab to describe, or every tab when absent.
        tab_id: Option<TabId>,
        /// Where the dispatcher sends the layout.
        response_sender: Sender<Option<SessionLayout>>,
    },
    /// A client names the placement target whose preview its frames carry,
    /// or ends its preview with `None`
    /// (`Server::set_pane_placement_preview`).
    SetPanePlacementPreview {
        /// The client whose frames carry the preview.
        client_id: ClientId,
        /// The pane and the destination tab the client previews.
        placement_target: Option<PanePlacementPreviewTarget>,
    },
    /// A client says whether its viewer keeps its keys in one of its local
    /// input modes (`Server::set_viewer_local_input_mode`).
    SetViewerLocalInputMode {
        /// The client whose viewer sent it.
        client_id: ClientId,
        /// Whether the viewer keeps its keys in a local input mode.
        is_viewer_local_input_mode_on: bool,
    },
    /// A client says what the server may do on its terminal's machine
    /// (`Server::set_viewer_consent`).
    SetViewerConsent {
        /// The client whose viewer sent it.
        client_id: ClientId,
        /// What the client lets the session do on its machine.
        viewer_consent: ViewerConsent,
    },
    /// A client confirms one tiled pane placement that it previews
    /// (`Server::confirm_pane_placement`).
    ConfirmPanePlacement {
        /// The client that confirmed the placement.
        client_id: ClientId,
        /// The id the client chose for the placement.
        command_id: CommandId,
        /// The pane being placed.
        source_pane_id: PaneId,
        /// Where the pane goes.
        placement_target: TiledPlacementTarget,
        /// The destination tab as the client draws it after the placement.
        expected_placed_tab_layout: Box<PlacedTabLayout>,
        /// The action the client's key fired to confirm, with the move count
        /// of the frame the key was typed against, or `None` when a mouse
        /// drop confirmed.
        fired_action: Option<FiredAction>,
    },
    /// A restart request whose restart check passed on the thread that asks:
    /// the caller asks this process to replace its own image with the binary at
    /// the path it started from. The dispatcher sets `is_restart_requested` and
    /// answers `()` on `response_sender`. The swap runs after the event loop
    /// ends.
    IpcRestart {
        /// Where the dispatcher answers that it took the restart.
        response_sender: Sender<()>,
    },
    /// A stand-in clipboard tool asks whether the session takes one more part
    /// of a copy, which brings the bytes the connection holds for that copy to
    /// `held_copy_byte_count`. The dispatcher answers `true` while
    /// `pane-clipboard-writes` allows writes and `held_copy_byte_count` is at
    /// most `max-copy-bytes`.
    IpcClipboardCopyPart {
        /// The bytes of the copy the connection would hold with the part.
        held_copy_byte_count: usize,
        /// Where the dispatcher sends its answer.
        response_sender: Sender<Result<(), koshi_ipc::protocol::ClipboardCopyRefusal>>,
    },
    /// The router revoked the grants whose secrets hash to
    /// `grant_token_hashes`
    /// ([`IpcRequestKind::EndRemoteGrants`](koshi_ipc::protocol::IpcRequestKind::EndRemoteGrants)).
    /// The dispatcher ends them at `ended_at` (`Server::end_remote_grants`),
    /// then answers.
    IpcEndRemoteGrants {
        /// The hashes of the revoked secrets.
        grant_token_hashes: Vec<String>,
        /// When the connection read the request.
        ended_at: SystemTime,
        /// Where the dispatcher answers once the grants ended.
        response_sender: Sender<()>,
    },
    /// A connection asks which attached client its transfer ticket names. The
    /// dispatcher answers with that client's label, or `None` when no client
    /// of the session holds the ticket.
    IpcFindTicketClient {
        /// The ticket the connection's Hello carried.
        transfer_ticket: ConnectionToken,
        /// Where the dispatcher sends the label.
        response_sender: Sender<Option<String>>,
    },
    /// A caller hands the session a request to hold until its `Commit`. The
    /// dispatcher answers at once.
    IpcPrepare {
        /// Where the dispatcher sends its answer.
        response_sender: Sender<()>,
    },
    /// A stand-in clipboard tool hands the session a copy of
    /// `copied_byte_count` bytes to hold until its `Commit`. The dispatcher
    /// answers `Ok` when `pane-clipboard-writes` allows writes and
    /// `copied_byte_count` is at most `max-copy-bytes`.
    IpcClipboardCopyPrepare {
        /// Every byte of the copy, counted.
        copied_byte_count: usize,
        /// Where the dispatcher sends its answer.
        response_sender: Sender<Result<(), koshi_ipc::protocol::ClipboardCopyRefusal>>,
    },
    /// A stand-in clipboard tool in `pane_id` hands the session a whole copy.
    /// When `pane-clipboard-writes` allows it and the copy is within
    /// `max-copy-bytes`, the client that takes the pane's copies gets it: the
    /// operator, or, with no operator, the one client attached to the pane's
    /// session. A recipient on another machine, or on this machine when the
    /// stand-in found no real clipboard tool, takes the copy as a host write.
    /// A recipient on this machine when the stand-in found a real
    /// tool takes the copy through that tool. The dispatcher answers the
    /// routing result or the typed refusal.
    IpcClipboardCopy {
        /// The pane the tool runs in.
        pane_id: PaneId,
        /// The `OSC 52` targets the tool names, before the session filters them.
        clipboard_targets: ClipboardTargets,
        /// Every byte of the copy.
        copied_bytes: Vec<u8>,
        /// Whether the stand-in found a real clipboard tool on this machine.
        has_local_clipboard_tool: bool,
        /// Where the dispatcher sends the routing result.
        response_sender: Sender<Result<bool, koshi_ipc::protocol::ClipboardCopyRefusal>>,
    },
    /// The grace window for the clients whose records came across an image
    /// swap has closed. The dispatcher detaches every one of those clients
    /// that has not attached again, and does nothing when they all have. An
    /// event whose `grace_window_id` is not the server's
    /// [`get_grace_window_id`](crate::server::Server::get_grace_window_id) is
    /// dropped.
    DropUnclaimedClients {
        /// The grace window this event closes.
        grace_window_id: u64,
        /// When the window closed, supplied by the producer. The handler reads
        /// this value, not the clock, and files each dropped client's view
        /// as detached at it.
        unclaimed_client_deadline: SystemTime,
    },
    /// The thread that writes one client's connection read a delivery off a
    /// queue where a frame or resync snapshot had found no room
    /// ([`WriterHandoff::take_owed_frame_mark`]). The event starts a pass of
    /// the serve loop, which handles nothing for it. The frame that did not
    /// fit left its view change in place. The pass's
    /// [`Server::push_due_frames`](crate::server::Server::push_due_frames)
    /// then puts the client's current frame on the queue once its frame pace
    /// lets a frame go. A paused subscriber takes its resync snapshot on the same
    /// pass instead.
    QueueRoomFreed,
    /// The thread that writes one client's connection took the frame or
    /// resync snapshot whose take the dispatcher asked to hear about
    /// ([`DeliveryReceiver::take_frame_taken_notice`](crate::runtime::delivery_queue::DeliveryReceiver::take_frame_taken_notice)).
    /// The event starts a pass of the serve loop, which handles nothing for
    /// it. The pass's
    /// [`Server::push_due_frames`](crate::server::Server::push_due_frames)
    /// then counts the marks of other clients' input that the taken frame
    /// named first as taken, and their expiry starts.
    QueuedFrameTaken,
    /// A program connected to one pane viewer socket.
    ViewerSocketAccepted {
        /// The environment variable naming the socket.
        variable_name: String,
        /// The process id of the connecting peer, when the OS reports it.
        peer_process_id: Option<u32>,
        /// The accepted stream, held until the dispatcher takes it.
        connection: Arc<Mutex<Option<koshi_ipc::transport::Connection>>>,
        /// Signals that the dispatcher took the event.
        acknowledgement_sender: SyncSender<()>,
        /// Identifies the listener that accepted the connection.
        listener_generation: u64,
    },
    /// A client answered a viewer socket request.
    ViewerSocketAnswer {
        /// The client whose connection carried the answer.
        client_id: ClientId,
        /// The request number the answer carries.
        viewer_socket_request_id: u64,
        /// Whether the client will carry the socket.
        is_accepted: bool,
    },
    /// Bytes read from a program connected to a viewer socket.
    ViewerSocketProgramBytes {
        /// The stream's request id.
        viewer_socket_request_id: u64,
        /// Bytes to forward to the receiving client.
        bytes: Vec<u8>,
        /// Signals that the dispatcher took the event.
        acknowledgement_sender: SyncSender<()>,
    },
    /// The program side of a viewer socket closed its writing direction.
    ViewerSocketProgramEnded {
        /// The stream's request id.
        viewer_socket_request_id: u64,
    },
    /// The session's writer thread closed a viewer socket relay after it
    /// drained the queued bytes.
    ViewerSocketRelayWriterFinished {
        /// The stream's request id.
        viewer_socket_request_id: u64,
    },
    /// A client sent a viewer socket frame or end marker.
    ViewerSocketClientFrame {
        /// The client whose connection carried the frame.
        client_id: ClientId,
        /// The frame.
        frame: koshi_ipc::viewer_socket_stream::ViewerSocketFrame,
    },
}

impl RuntimeEvent {
    /// The attached client whose own connection carried this event: the client
    /// a key, paste, mouse round, resize, cell size, outer terminal focus
    /// loss, placement request, local input mode report, action answer, proof
    /// of a held attach answer or detach names, and the client
    /// a command from a key binding or a mouse event names as its source.
    /// `None` for every other event, such as a pane's output, a command or
    /// request from the CLI, an attach, a clipboard copy, a read of
    /// `koshi.kdl`, and the session's own timers.
    ///
    /// Example: `koshi focus-pane --client <bob>` arrives as an
    /// [`Ipc`](Self::Ipc) event with a CLI source, and names no sending client.
    #[must_use]
    pub fn find_sending_client_id(&self) -> Option<ClientId> {
        match self {
            RuntimeEvent::Resize { client_id, .. }
            | RuntimeEvent::CellSize { client_id, .. }
            | RuntimeEvent::ClientDetached { client_id, .. }
            | RuntimeEvent::ClientAttachAnswerReceived { client_id }
            | RuntimeEvent::ClientInput { client_id, .. }
            | RuntimeEvent::ClientAcceptedInputRefusal { client_id, .. }
            | RuntimeEvent::KeyInput { client_id, .. }
            | RuntimeEvent::ClientKeyboard { client_id, .. }
            | RuntimeEvent::ClientMouse { client_id, .. }
            | RuntimeEvent::MouseInput { client_id, .. }
            | RuntimeEvent::OuterTerminalFocusChanged { client_id, .. }
            | RuntimeEvent::HostPaste { client_id, .. }
            | RuntimeEvent::HostDragAndDrop { client_id, .. }
            | RuntimeEvent::ClientPaste { client_id, .. }
            | RuntimeEvent::ClientActionAnswer { client_id, .. }
            | RuntimeEvent::ForwardStartAnswer { client_id, .. }
            | RuntimeEvent::OpenOnViewerAnswer { client_id, .. }
            | RuntimeEvent::ClipboardReadAnswer { client_id, .. }
            | RuntimeEvent::FindPaneLink { client_id, .. }
            | RuntimeEvent::ClientDeclineDownload { client_id, .. }
            | RuntimeEvent::SetPanePlacementPreview { client_id, .. }
            | RuntimeEvent::SetViewerLocalInputMode { client_id, .. }
            | RuntimeEvent::SetViewerConsent { client_id, .. }
            | RuntimeEvent::ConfirmPanePlacement { client_id, .. }
            | RuntimeEvent::ViewerSocketAnswer { client_id, .. }
            | RuntimeEvent::ViewerSocketClientFrame { client_id, .. } => Some(*client_id),
            RuntimeEvent::Ipc {
                command_envelope, ..
            } => match command_envelope.command_source {
                CommandSource::KeyBinding { client_id } | CommandSource::Mouse { client_id } => {
                    Some(client_id)
                }
                CommandSource::InSessionCli { .. } | CommandSource::ExternalCli { .. } => None,
            },
            RuntimeEvent::PtyReadable { .. }
            | RuntimeEvent::Quit
            | RuntimeEvent::AppConfigFileRead { .. }
            | RuntimeEvent::PostSessionNotification { .. }
            | RuntimeEvent::IpcClientAction { .. }
            | RuntimeEvent::IpcForwardStart { .. }
            | RuntimeEvent::IpcOpenOnViewer { .. }
            | RuntimeEvent::IpcClipboardRead { .. }
            | RuntimeEvent::IpcViewerRequestCallerLeft { .. }
            | RuntimeEvent::PaneLinkFileCheckFinished { .. }
            | RuntimeEvent::IpcListPaneListeningPorts { .. }
            | RuntimeEvent::IpcOfferDownload { .. }
            | RuntimeEvent::IpcWithdrawDownloadOffer { .. }
            | RuntimeEvent::IpcOpenDownload { .. }
            | RuntimeEvent::IpcDownloadTransferEnded { .. }
            | RuntimeEvent::IpcAttach { .. }
            | RuntimeEvent::IpcDiscovery { .. }
            | RuntimeEvent::IpcLayout { .. }
            | RuntimeEvent::IpcRestart { .. }
            | RuntimeEvent::IpcClipboardCopyPart { .. }
            | RuntimeEvent::IpcPrepare { .. }
            | RuntimeEvent::IpcFindTicketClient { .. }
            | RuntimeEvent::IpcEndRemoteGrants { .. }
            | RuntimeEvent::IpcClipboardCopyPrepare { .. }
            | RuntimeEvent::IpcClipboardCopy { .. }
            | RuntimeEvent::DropUnclaimedClients { .. }
            | RuntimeEvent::ListeningPortScanFinished { .. }
            | RuntimeEvent::QueueRoomFreed
            | RuntimeEvent::QueuedFrameTaken
            | RuntimeEvent::ViewerSocketAccepted { .. }
            | RuntimeEvent::ViewerSocketProgramBytes { .. }
            | RuntimeEvent::ViewerSocketProgramEnded { .. }
            | RuntimeEvent::ViewerSocketRelayWriterFinished { .. } => None,
        }
    }
}

/// The pane command that made a forward start, a viewer open or a clipboard
/// read, and waits for its answer.
#[derive(Debug, Clone)]
pub struct ViewerRequestCaller {
    /// The number the session's IPC server filed the caller's connection under.
    pub connection_number: u64,
    /// Where the dispatcher sends the answer.
    pub response_sender: Sender<IpcResult>,
}

/// What the dispatcher minted for one [`RuntimeEvent::IpcAttach`]: the client
/// record, the session it joined, the session's notification queue and every
/// pane the session holds for the attach reply, the receiving end of the client's own event queue, what waits
/// beside that queue for the client's writing thread, and the session's shared
/// ending notice.
///
/// The whole of it comes out of one dispatcher turn: the notification queue
/// holds every post before the queue's first event.
#[derive(Debug)]
pub struct AttachAccepted {
    /// The id the dispatcher minted for this client.
    pub client_id: ClientId,
    /// The session the client joined.
    pub session_id: SessionId,
    /// The session's notification queue as it stands.
    pub notification_queue: NotificationQueue,
    /// Every pane the session holds, in pane id order, each with whether it
    /// waits for a person.
    pub held_panes: Vec<HeldPane>,
    /// The client's event queue. Dropping it ends the subscription.
    pub deliveries: DeliveryReceiver,
    /// Shared with the session. This client's writing thread takes the bytes
    /// that wait for the client's own terminal from it before each delivery,
    /// and the owed-frame mark after each delivery.
    pub writer_handoff: Arc<WriterHandoff>,
    /// Shared with the session. This client's writing thread reads the session
    /// ending from it even when the queue above is full, and the session reads
    /// from it when that thread has written the last frame.
    pub ending_notice: Arc<EndingNotice>,
    /// The fresh secret this attach minted. Presenting it on the next attach
    /// takes back the view this client leaves behind when it detaches.
    pub resume_token: ConnectionToken,
    /// The pane region the session holds for this client, exactly as the
    /// attach reported it.
    pub pane_area: Option<PaneArea>,
    /// The `request_id` of the last input the session took from the client
    /// record this attach took back, or `None` when it took back none.
    pub last_taken_request_id: Option<u64>,
}

/// How a client's event stream ends: the last frame that client's writing
/// thread writes before it stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnding {
    /// The session ended.
    Quit,
    /// The session is replacing its own process image. A client that reads this
    /// waits for the session's new socket and attaches again on it.
    Restarting,
}

/// A count of running work, such as client writing threads or requests
/// waiting for their answer to be written, that a thread can wait on until it
/// reaches zero.
///
/// Example: two writing threads run, and one ends while the other blocks in
/// its write → [`wait_until_none_run`](Self::wait_until_none_run) returns `1`
/// at its deadline.
#[derive(Debug, Default)]
pub(crate) struct RunningCount {
    /// How many are running.
    running_count: Mutex<usize>,
    /// Notified each time one ends.
    run_ended: Condvar,
}

impl RunningCount {
    /// Count one more as running. Paired with
    /// [`record_ended`](Self::record_ended).
    pub(crate) fn record_started(&self) {
        *self.lock_running_count() += 1;
    }

    /// Count one as ended, and wake every thread in
    /// [`wait_until_none_run`](Self::wait_until_none_run).
    pub(crate) fn record_ended(&self) {
        *self.lock_running_count() -= 1;
        self.run_ended.notify_all();
    }

    /// Wait until none runs, or until `deadline` passes, and return how many
    /// still run. A `deadline` already past reads the count without waiting.
    pub(crate) fn wait_until_none_run(&self, deadline: Instant) -> usize {
        let (running_count, _) = self
            .run_ended
            .wait_timeout_while(
                self.lock_running_count(),
                deadline.saturating_duration_since(Instant::now()),
                |running_count| *running_count > 0,
            )
            .unwrap_or_else(PoisonError::into_inner);
        *running_count
    }

    /// The lock on the count, taken back from a thread that panicked while it
    /// held it.
    fn lock_running_count(&self) -> MutexGuard<'_, usize> {
        self.running_count
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the session and every attached client's writing thread share about the
/// session's last frame.
///
/// Publishing that frame raises the notice. A writing thread reads it at the
/// top of each turn: raised, it writes each viewer action request still queued
/// for that client, drops every other queued delivery, writes the frame the
/// notice names, and ends. The queue each client reads is
/// bounded: a published last frame does not reach a client whose queue is
/// full, and the notice reaches that client instead. A client whose queue the
/// server closed already left the session, and its writing thread writes its
/// own goodbye.
///
/// The notice counts the writing threads that have not ended. Each one ends
/// right after it writes the last frame. The session waits in
/// [`wait_until_writers_end`](Self::wait_until_writers_end) for the count to
/// reach zero before it replaces its own process image or tears the process
/// down.
///
/// Before → after: a client's queue holds its full 1024 deliveries when the
/// session quits → the quit does not fit the queue, the writing thread reads
/// the raised notice at its next turn, writes the quit frame, and the client
/// says the session ended instead of reading end of stream.
#[derive(Debug, Default)]
pub struct EndingNotice {
    /// Which frame ends every attached client's stream; empty while the session
    /// serves. Set once: the session is ending by then.
    session_ending: OnceLock<SessionEnding>,
    /// How many client writing threads have started and not yet ended.
    running_writers: RunningCount,
}

impl EndingNotice {
    /// Raise the notice: every attached client's writing thread writes
    /// `session_ending`'s frame at its next turn. The notice keeps the ending it was
    /// raised with first.
    pub fn raise_session_ending(&self, session_ending: SessionEnding) {
        let _ = self.session_ending.set(session_ending);
    }

    /// How every attached client's stream ends, or `None` while the session
    /// serves.
    #[must_use]
    pub fn get_session_ending(&self) -> Option<SessionEnding> {
        self.session_ending.get().copied()
    }

    /// Count one client writing thread as started. Paired with
    /// [`record_writer_ended`](Self::record_writer_ended).
    pub fn record_writer_started(&self) {
        self.running_writers.record_started();
    }

    /// Count one client writing thread as ended, and wake every thread in
    /// [`wait_until_writers_end`](Self::wait_until_writers_end).
    pub fn record_writer_ended(&self) {
        self.running_writers.record_ended();
    }

    /// Wait until no client writing thread is running, or until `deadline`
    /// passes, and return how many still run. A `deadline` already past reads
    /// the count without waiting.
    ///
    /// Example: two writing threads run, and one ends while the other blocks in
    /// its write → the call returns `1` at `deadline`.
    #[must_use]
    pub fn wait_until_writers_end(&self, deadline: Instant) -> usize {
        self.running_writers.wait_until_none_run(deadline)
    }
}

#[cfg(test)]
mod tests;
