//! What an attached client is told after the attach reply: the picture to
//! draw, a pane placement the session committed, a pane that began or stopped
//! waiting for a person, a pane that closed, the end of the stream, and the
//! session's notifications. [`SessionEvent`](crate::event::SessionEvent)
//! is every JSON frame after the reply.
//!
//! Pane content travels in painted updates, which are binary frames
//! ([`painted_update`](crate::painted_update)). Image placements in an
//! update's [`PaintedFrame`](crate::frame::PaintedFrame) name connection-local
//! records. A record the client has not received follows the update as one
//! [`ImageContentStart`](crate::event::SessionEvent::ImageContentStart) event
//! and its image chunk frames, which are binary
//! ([`image_chunk`](crate::image_chunk)). The client keeps each record until
//! an [`ImageContentReleased`](crate::event::SessionEvent::ImageContentReleased)
//! event names it or an
//! [`ImageCacheReset`](crate::event::SessionEvent::ImageCacheReset) event
//! arrives, and each update that follows names a kept record without its
//! RGBA bytes.
//!
//! [`NotificationPosted`](crate::event::SessionEvent::NotificationPosted)
//! carries one entry the session's notification queue took. The attach reply
//! ([`IpcResult::Attached`](crate::protocol::IpcResult::Attached)) and
//! [`Resync`](crate::event::SessionEvent::Resync) carry the whole queue, and
//! every pane the session holds with whether it waits for a person
//! ([`HeldPane`](koshi_core::attention::HeldPane)).
//!
//! The following frames are not session facts.
//! [`Resync`](crate::event::SessionEvent::Resync) is the first: the server
//! sends it after a client's queue overflowed. It names how many deliveries
//! went missing, and carries the rejections of the client's commands that the
//! session held since the overflow.
//! [`MouseAnswer`](crate::event::SessionEvent::MouseAnswer) is the second: it
//! answers one [`IpcRequestKind::Mouse`](crate::protocol::IpcRequestKind::Mouse)
//! or [`IpcRequestKind::NumberedMouse`](crate::protocol::IpcRequestKind::NumberedMouse)
//! request and goes to the client that sent it.
//! [`HostWrite`](crate::event::SessionEvent::HostWrite) is the third: bytes
//! for the terminal the client runs in, such as an OSC 9 notification.
//! [`ClipboardCopyRequested`](crate::event::SessionEvent::ClipboardCopyRequested)
//! is the fourth: a copy for the client's clipboard. The first bytes of a copy
//! longer than
//! [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`](crate::protocol::MAX_CLIPBOARD_COPY_PART_BYTE_COUNT)
//! go ahead of it as
//! [`ClipboardCopyPart`](crate::event::SessionEvent::ClipboardCopyPart) frames.
//! [`SwitchTo`](crate::event::SessionEvent::SwitchTo) is the fifth: it names
//! the session the client leaves this one for.
//! [`CommandRejected`](crate::event::SessionEvent::CommandRejected) is the
//! sixth: it names a command from the client's key binding, its pane
//! placement confirmation, or a floating pane move from its mouse round, that
//! the session rejected.
//! [`Pong`](crate::event::SessionEvent::Pong) is the seventh: the session
//! writes one to a client whose `Attach` named a `link_timeout_ms` whenever it
//! has written that client nothing for a third of it.
//! [`ClientActionRequested`](crate::event::SessionEvent::ClientActionRequested)
//! is the eighth: it asks the client to run one viewer-local action that
//! `koshi actions run` named, and to answer.
//! [`ForwardStartRequested`](crate::event::SessionEvent::ForwardStartRequested)
//! asks the client to start one forward and answer.
//! [`OpenOnViewerRequested`](crate::event::SessionEvent::OpenOnViewerRequested)
//! asks the client to open ordered viewer targets and answer.
//! [`ClipboardReadRequested`](crate::event::SessionEvent::ClipboardReadRequested)
//! asks the client to read its clipboard and answer.
//! [`RoundTripAnswer`](crate::event::SessionEvent::RoundTripAnswer) answers one
//! [`IpcRequestKind::MeasureRoundTrip`](crate::protocol::IpcRequestKind::MeasureRoundTrip)
//! request of the client.
//! [`PaneLinkFound`](crate::event::SessionEvent::PaneLinkFound) answers one
//! [`IpcRequestKind::FindPaneLink`](crate::protocol::IpcRequestKind::FindPaneLink)
//! request of the client.

use std::time::SystemTime;

use koshi_core::action::ActionReference;
use koshi_core::attention::{AttentionReason, HeldPane};
use koshi_core::command::PanePlacementTarget;
use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::event::{HeldCommandRejection, RejectReason};
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId, TabId};
use koshi_core::notification::{NotificationEntry, NotificationQueue};
use serde::{Deserialize, Serialize};

use crate::frame::FrameImageTransfer;
use crate::machine_uptime::MachineUptime;
use crate::transfer::TransferId;
use crate::wire::{MaybeKnown, WireName, WireVariants};

/// An event as a client reads it: it may name a frame this build does not
/// have.
pub type IncomingEvent = MaybeKnown<SessionEvent>;

/// The most identities one [`SessionEvent::ImageContentReleased`] frame
/// names: 4096.
pub const MAX_RELEASED_IMAGE_CONTENT_COUNT: usize = 4_096;

/// One frame on an attached client's event stream.
///
/// A field this build does not know is ignored: a frame from a newer koshi
/// reads. A whole frame this build has no name for arrives as
/// [`MaybeKnown::Unknown`] through [`IncomingEvent`], and the client skips it
/// and keeps reading. A frame missing a field this build needs is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEvent {
    /// Drop every connection-local image record before the next painted
    /// update.
    ImageCacheReset,
    /// Metadata for one image record whose pixels follow in image chunk
    /// frames ([`image_chunk`](crate::image_chunk)).
    ImageContentStart {
        /// The image record and its exact RGBA byte count.
        image_transfer: FrameImageTransfer,
    },
    /// Drop the image records with these connection-local identities. The
    /// newest painted update shows none of them. After a painted update that
    /// stops showing a record, the release of that record follows the update
    /// and goes before the records that follow the update. One frame names at
    /// most [`MAX_RELEASED_IMAGE_CONTENT_COUNT`] identities.
    ImageContentReleased {
        /// The identities of the records the client drops.
        image_content_ids: Vec<u64>,
    },
    /// A checked pane placement committed in the session.
    PanePlacementCommitted {
        /// The command whose transaction committed this placement.
        command_id: CommandId,
        /// The panes the placement takes from their source: the source pane
        /// alone, or every pane of a floating pane that docks whole, in
        /// layout order. A swap names its source pane and not the pane it
        /// exchanges with.
        source_pane_ids: Vec<PaneId>,
        /// The tab that owned the panes before the placement; `None` when they
        /// floated. A message without `source_tab_id` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        source_tab_id: Option<TabId>,
        /// The tab that owns the panes after the placement; `None` when they
        /// float. A message without `destination_tab_id` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        destination_tab_id: Option<TabId>,
        /// The checked swap or insertion target used by the transaction.
        placement_target: PanePlacementTarget,
    },
    /// A pane of the session began to wait for a person, or the reason it
    /// waits changed. Sent once to every attached client.
    PaneAttentionRaised {
        /// The pane that waits.
        pane_id: PaneId,
        /// The tab that holds the pane; `None` when the pane floats. A message
        /// without `tab_id` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        tab_id: Option<TabId>,
        /// What the pane's program sent most recently.
        reason: AttentionReason,
        /// The read time of the first signal since the pane last stopped
        /// waiting.
        raised_at: SystemTime,
    },
    /// A pane of the session stopped waiting for a person. Sent once to every
    /// attached client.
    PaneAttentionCleared {
        /// The pane that stopped waiting.
        pane_id: PaneId,
        /// The tab that holds the pane; `None` when the pane floats. A message
        /// without `tab_id` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        tab_id: Option<TabId>,
        /// The client that attended the pane. `None` when the pane's program
        /// withdrew its notification. A message without `client_id` is
        /// refused.
        #[serde(deserialize_with = "Option::deserialize")]
        client_id: Option<ClientId>,
    },
    /// A pane of the session closed: the session holds it no more. Sent once
    /// to every attached client.
    PaneRemoved {
        /// The pane that closed.
        pane_id: PaneId,
    },
    /// The session is over: its last tab closed, a quit command was applied,
    /// or its last pane's child exited. A terminal frame — nothing follows it.
    Quit,
    /// The session server is replacing its own process image with the binary
    /// now on disk. Its socket goes away and comes back under a new connection
    /// token, and the client attaches again naming the client id it holds. A
    /// terminal frame — nothing follows it.
    Restarting,
    /// The server detached this client. The last frame the server writes on
    /// this connection; the session keeps running and the client may attach
    /// again.
    Detached,
    /// The client's queue overflowed, and the client missed every delivery
    /// until this frame, apart from the command rejections it carries. The
    /// painted update that follows, when the screen changed, shows the
    /// session as it stands.
    Resync {
        /// How many deliveries the client missed.
        dropped_event_count: u64,
        /// The session's notification queue as it stands. The client takes
        /// every entry of it that it does not hold.
        notification_queue: NotificationQueue,
        /// Every pane the session holds, in pane id order, each with whether
        /// it waits for a person.
        held_panes: Vec<HeldPane>,
        /// The rejections of this client's commands that the session held
        /// since the overflow, oldest first, each run of equal rejections in
        /// a row as one [`HeldCommandRejection`]. At most
        /// [`MAX_QUEUED_NOTIFICATION_COUNT`](koshi_core::notification::MAX_QUEUED_NOTIFICATION_COUNT)
        /// runs.
        held_command_rejections: Vec<HeldCommandRejection>,
        /// How many runs of held rejections the session dropped for room,
        /// oldest first.
        dropped_command_rejection_count: u64,
        /// Every pane download offered to this client that has not ended, in
        /// download id order. The client drops each offer it holds that the
        /// list does not name, and adds each offer the list names that it
        /// does not hold.
        download_offers: Vec<HeldDownloadOffer>,
        /// The whole set of pane listening ports this client may receive
        /// automatic forwards of, in port order, when the session holds
        /// one for this client; `None` when it holds none. The client
        /// takes the set as its received set.
        pane_listening_ports: Option<Vec<crate::forward_stream::PaneListeningPort>>,
        /// Every request of a pane command that waits for this client's
        /// answer, in [`ViewerRequest`] order. The client drops each request it
        /// holds that the list does not name.
        waiting_viewer_requests: Vec<ViewerRequest>,
    },
    /// The session's notification queue took one post. Sent once to every
    /// attached client.
    NotificationPosted {
        /// The queue's revision after the post. A client drops a post whose
        /// revision is not above the last revision it took from the queue's
        /// owner and epoch.
        revision: u64,
        /// The entry the post added, or the newest entry the post merged into,
        /// under that entry's existing id with its new `repeat_count`.
        posted_entry: NotificationEntry,
    },
    /// What one round of mouse actions did. Sent once per
    /// [`IpcRequestKind::Mouse`](crate::protocol::IpcRequestKind::Mouse)
    /// or [`IpcRequestKind::NumberedMouse`](crate::protocol::IpcRequestKind::NumberedMouse)
    /// request.
    MouseAnswer {
        /// The `request_id` of the round being answered.
        request_id: u64,
        /// One entry per action in the round that had something to report, in
        /// the order those actions ran. An empty list is the normal case: the
        /// session ran the round and had nothing to say.
        mouse_answers: Vec<koshi_core::mouse::MouseAnswer>,
    },
    /// Bytes for the terminal this client runs in, written to it verbatim in
    /// one write.
    HostWrite {
        /// The whole host write. Written as one base64 string: the two bytes
        /// `[104, 105]` are `"aGk="`.
        #[serde(with = "crate::bytes")]
        host_write_bytes: Vec<u8>,
    },
    /// Put a copy on this client's clipboard.
    ///
    /// The copy is the bytes of every
    /// [`ClipboardCopyPart`](Self::ClipboardCopyPart) the client read since
    /// its last `ClipboardCopyRequested`, then these bytes.
    ClipboardCopyRequested {
        /// The pane the copy was made in.
        pane_id: PaneId,
        /// The `OSC 52` targets of the copy: each of `c`, `p`, `q`, `s` and
        /// `0` to `7` at most once, in byte order. Empty for the default
        /// target of the client's terminal.
        clipboard_targets: String,
        /// The last bytes of the copy, at most
        /// [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`](crate::protocol::MAX_CLIPBOARD_COPY_PART_BYTE_COUNT).
        /// Written as one base64 string.
        #[serde(with = "crate::bytes")]
        copied_bytes: Vec<u8>,
        /// Whether a program in the pane made the copy, and not the person at
        /// this client.
        is_program_copy: bool,
    },
    /// The first bytes of a copy longer than
    /// [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`](crate::protocol::MAX_CLIPBOARD_COPY_PART_BYTE_COUNT).
    /// The client holds them until the
    /// [`ClipboardCopyRequested`](Self::ClipboardCopyRequested) that follows.
    /// A client whose link to the session drops discards the bytes it holds.
    ///
    /// Example: a copy of 30000000 bytes arrives as two `ClipboardCopyPart`
    /// frames of 12582747 bytes, then one `ClipboardCopyRequested` frame of
    /// 4834506 bytes.
    ClipboardCopyPart {
        /// Exactly
        /// [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`](crate::protocol::MAX_CLIPBOARD_COPY_PART_BYTE_COUNT)
        /// bytes. Written as one base64 string.
        #[serde(with = "crate::bytes")]
        copied_bytes: Vec<u8>,
    },
    /// The client drops this session and attaches to the named one.
    SwitchTo {
        /// The session to attach to. With no `owner_user_id`, the client reads
        /// that session's socket and connection token from the endpoint file
        /// keyed by this id, and looks in the shared directory when this user's
        /// runtime directory holds none.
        session_id: SessionId,
        /// The user id whose folder of the shared directory advertises
        /// `session_id`. The client reads the socket in that one folder. A
        /// message without `owner_user_id` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        owner_user_id: Option<u32>,
    },
    /// The session rejected a command this client's key binding sent, a pane
    /// placement this client confirmed
    /// ([`ConfirmPanePlacement`](crate::protocol::IpcRequestKind::ConfirmPanePlacement)),
    /// or a floating pane move from this client's mouse round. Sent to that
    /// client alone. A client whose queue is full reads the rejection in the
    /// next [`Resync`](SessionEvent::Resync) instead. A key-bound command
    /// whose target is a direction or the next or previous floating pane,
    /// rejected as [`RejectReason::TargetNotFound`], is not reported.
    CommandRejected {
        /// The rejected command.
        command_id: CommandId,
        /// The action the client's key fired, exactly as the request named
        /// it, or `None` when no key fired the command. A message without
        /// `fired_action` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        fired_action: Option<ActionReference>,
        /// Why the session rejected the command.
        reject_reason: RejectReason,
        /// The session's hint for resolving the rejection, or `None` when it
        /// has none. A message without `help` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        help: Option<String>,
    },
    /// A heartbeat from the session. Written to a client whose `Attach` named
    /// a `link_timeout_ms` whenever the session has written that client
    /// nothing for a third of it. Carries nothing.
    Pong,
    /// The answer to the client's
    /// [`MeasureRoundTrip`](crate::protocol::IpcRequestKind::MeasureRoundTrip).
    RoundTripAnswer {
        /// The `request_id` of the answered request.
        request_id: u64,
        /// The uptime of the session's machine when it wrote this answer, or
        /// `None` when its system does not give it.
        session_uptime: Option<MachineUptime>,
    },
    /// The answer to the client's
    /// [`FindPaneLink`](crate::protocol::IpcRequestKind::FindPaneLink).
    PaneLinkFound {
        /// The `request_id` of the answered request.
        request_id: u64,
        /// What the requested cell names.
        pane_link: crate::protocol::PaneLink,
    },
    /// Run `action_reference`, a viewer-local action, as this client's key
    /// would run it in the client's current mode, then send one
    /// [`ClientActionAnswer`](crate::protocol::IpcRequestKind::ClientActionAnswer)
    /// carrying `client_action_request_id`. Sent to that client alone, for a
    /// [`RunClientAction`](crate::protocol::IpcRequestKind::RunClientAction).
    ClientActionRequested {
        /// The number the answer carries.
        client_action_request_id: u64,
        /// The action to run, such as `core:toggle-notification-center`.
        action_reference: ActionReference,
    },
    /// The session offers this client files that `koshi download` named in
    /// a pane. Sent to that client alone. The client saves them through
    /// [`OpenDownload`](crate::protocol::IpcRequestKind::OpenDownload) or
    /// declines them through
    /// [`DeclineDownload`](crate::protocol::IpcRequestKind::DeclineDownload).
    DownloadOffered {
        /// The id of the offer.
        download_id: TransferId,
        /// What the offer holds.
        offer_summary: DownloadOfferSummary,
    },
    /// The offer `download_id` ended before this client saved it: the
    /// `koshi download` that made it ended, or a session restart kept it and
    /// no `koshi download` bound to it again. Sent to the client the offer was
    /// made to.
    DownloadOfferWithdrawn {
        /// The id of the offer.
        download_id: TransferId,
    },
    /// Start one forward in this client, then send one
    /// [`ForwardStartAnswer`](crate::protocol::IpcRequestKind::ForwardStartAnswer)
    /// carrying `forward_start_request_id`. Sent to that client alone,
    /// for a [`StartForward`](crate::protocol::IpcRequestKind::StartForward).
    ForwardStartRequested {
        /// The number the answer carries.
        forward_start_request_id: u64,
        /// The pane whose receiving terminal carries the forward.
        pane_id: PaneId,
        /// Which machine listens.
        direction: crate::forward_stream::ForwardDirection,
        /// The listen end to start.
        listen_end: crate::forward_stream::ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: crate::forward_stream::ForwardConnectEnd,
    },
    /// Open ordered targets in this viewer, then send one
    /// [`OpenOnViewerAnswer`](crate::protocol::IpcRequestKind::OpenOnViewerAnswer)
    /// carrying `open_on_viewer_request_id`. Sent to that client alone.
    OpenOnViewerRequested {
        /// The number the answer carries.
        open_on_viewer_request_id: u64,
        /// The pane whose receiving terminal handles the request.
        pane_id: PaneId,
        /// The viewer targets in the order they open.
        #[serde(deserialize_with = "crate::protocol::deserialize_viewer_open_targets")]
        targets: Vec<crate::protocol::ViewerOpenTarget>,
        /// How the viewer opens each target.
        options: crate::protocol::ViewerOpenOptions,
    },
    /// Read this viewer's clipboard, then send one
    /// [`ClipboardReadAnswer`](crate::protocol::IpcRequestKind::ClipboardReadAnswer)
    /// carrying `clipboard_read_request_id`. Sent to that client alone.
    ClipboardReadRequested {
        /// The number the answer carries.
        clipboard_read_request_id: u64,
        /// The pane whose receiving terminal reads the clipboard.
        pane_id: PaneId,
    },
    /// Relay one connection to this viewer's socket named `variable_name`,
    /// then send one
    /// [`ViewerSocketAnswer`](crate::protocol::IpcRequestKind::ViewerSocketAnswer)
    /// carrying `viewer_socket_request_id`. Sent to that client alone.
    ViewerSocketRequested {
        /// The number the answer and stream frames carry.
        viewer_socket_request_id: u64,
        /// The pane whose receiving terminal receives the stream.
        pane_id: PaneId,
        /// The environment variable whose value names the socket on each machine.
        variable_name: String,
    },
    /// The pane command that made `viewer_request` of this client ended before
    /// the client answered it. The client takes the question about it away. Sent
    /// to that client alone.
    ViewerRequestWithdrawn {
        /// The request that waits for no answer.
        viewer_request: ViewerRequest,
    },
    /// The whole set of TCP ports pane programs listen on, in port order.
    /// Sent to a client alone, only while it may receive automatic
    /// forwards. The client forwards each port by itself where its
    /// consent allows.
    PaneListeningPortsChanged {
        /// Every pane listening port, in port order.
        pane_listening_ports: Vec<crate::forward_stream::PaneListeningPort>,
    },
}

/// One request of a pane command that a client answers once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ViewerRequest {
    /// An [`OpenOnViewerRequested`](SessionEvent::OpenOnViewerRequested).
    OpenOnViewer {
        /// The number the request carried.
        open_on_viewer_request_id: u64,
    },
    /// A [`ClipboardReadRequested`](SessionEvent::ClipboardReadRequested).
    ClipboardRead {
        /// The number the request carried.
        clipboard_read_request_id: u64,
    },
    /// A [`ForwardStartRequested`](SessionEvent::ForwardStartRequested).
    ForwardStart {
        /// The number the request carried.
        forward_start_request_id: u64,
    },
}

/// One pane download offered to a client that has not ended, as
/// [`SessionEvent::Resync`] names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldDownloadOffer {
    /// The id of the offer.
    pub download_id: TransferId,
    /// What the offer holds.
    pub offer_summary: DownloadOfferSummary,
}

impl SessionEvent {
    /// The frame's name, e.g. `"PanePlacementCommitted"`, with none of its payload.
    /// Written on log lines.
    #[must_use]
    pub fn get_event_name(&self) -> &'static str {
        match self {
            SessionEvent::ImageCacheReset => "ImageCacheReset",
            SessionEvent::ImageContentStart { .. } => "ImageContentStart",
            SessionEvent::ImageContentReleased { .. } => "ImageContentReleased",
            SessionEvent::PanePlacementCommitted { .. } => "PanePlacementCommitted",
            SessionEvent::PaneAttentionRaised { .. } => "PaneAttentionRaised",
            SessionEvent::PaneAttentionCleared { .. } => "PaneAttentionCleared",
            SessionEvent::PaneRemoved { .. } => "PaneRemoved",
            SessionEvent::Quit => "Quit",
            SessionEvent::Restarting => "Restarting",
            SessionEvent::Detached => "Detached",
            SessionEvent::Resync { .. } => "Resync",
            SessionEvent::NotificationPosted { .. } => "NotificationPosted",
            SessionEvent::MouseAnswer { .. } => "MouseAnswer",
            SessionEvent::HostWrite { .. } => "HostWrite",
            SessionEvent::ClipboardCopyRequested { .. } => "ClipboardCopyRequested",
            SessionEvent::ClipboardCopyPart { .. } => "ClipboardCopyPart",
            SessionEvent::SwitchTo { .. } => "SwitchTo",
            SessionEvent::CommandRejected { .. } => "CommandRejected",
            SessionEvent::Pong => "Pong",
            SessionEvent::RoundTripAnswer { .. } => "RoundTripAnswer",
            SessionEvent::PaneLinkFound { .. } => "PaneLinkFound",
            SessionEvent::ClientActionRequested { .. } => "ClientActionRequested",
            SessionEvent::DownloadOffered { .. } => "DownloadOffered",
            SessionEvent::DownloadOfferWithdrawn { .. } => "DownloadOfferWithdrawn",
            SessionEvent::ForwardStartRequested { .. } => "ForwardStartRequested",
            SessionEvent::OpenOnViewerRequested { .. } => "OpenOnViewerRequested",
            SessionEvent::ClipboardReadRequested { .. } => "ClipboardReadRequested",
            SessionEvent::ViewerSocketRequested { .. } => "ViewerSocketRequested",
            SessionEvent::ViewerRequestWithdrawn { .. } => "ViewerRequestWithdrawn",
            SessionEvent::PaneListeningPortsChanged { .. } => "PaneListeningPortsChanged",
        }
    }
}

impl WireVariants for SessionEvent {
    /// Every frame this build has. A variant added to [`SessionEvent`] is
    /// added here and to [`SessionEvent::get_event_name`] in the same change.
    const VARIANTS: &'static [&'static str] = &[
        "ImageCacheReset",
        "ImageContentStart",
        "ImageContentReleased",
        "PanePlacementCommitted",
        "PaneAttentionRaised",
        "PaneAttentionCleared",
        "PaneRemoved",
        "Quit",
        "Restarting",
        "Detached",
        "Resync",
        "NotificationPosted",
        "MouseAnswer",
        "HostWrite",
        "ClipboardCopyRequested",
        "ClipboardCopyPart",
        "SwitchTo",
        "CommandRejected",
        "Pong",
        "RoundTripAnswer",
        "PaneLinkFound",
        "ClientActionRequested",
        "DownloadOffered",
        "DownloadOfferWithdrawn",
        "ForwardStartRequested",
        "OpenOnViewerRequested",
        "ClipboardReadRequested",
        "ViewerSocketRequested",
        "ViewerRequestWithdrawn",
        "PaneListeningPortsChanged",
    ];
}

impl WireName for SessionEvent {
    fn get_wire_name(&self) -> &'static str {
        self.get_event_name()
    }
}

#[cfg(test)]
mod tests;
