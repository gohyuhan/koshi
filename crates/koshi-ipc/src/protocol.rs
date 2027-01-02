//! Wire messages for the control socket.
//!
//! An exchange is one [`IpcRequest`](crate::protocol::IpcRequest) and the
//! [`IpcResponse`](crate::protocol::IpcResponse) answering it. The response
//! repeats the request's `request_id`. A response to bytes that could not be
//! read as a request carries no `request_id`.
//!
//! Every connection opens with
//! [`IpcRequestKind::Hello`](crate::protocol::IpcRequestKind::Hello). It
//! settles the two facts that hold for the whole connection: the protocol
//! version both sides use, and the
//! [`ConnectionToken`](crate::protocol::ConnectionToken) the caller presents.
//! No request after it repeats them.
//!
//! This module is the vocabulary only. Framing and sockets belong to the
//! transport layer. The Hello checks belong to [`handshake`](crate::handshake).

use koshi_core::clipboard::ClipboardTargets;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::transfer::{
    DownloadRefusal, OsFamily, TransferEntry, TransferFailure, TransferId, UploadRefusal,
};
use koshi_core::action::ActionReference;
use koshi_core::attention::HeldPane;
use koshi_core::client::ClientOrigin;
use koshi_core::command::{
    Command, CommandEnvelope, CommandResult, CommandSource, MoveFloatingPaneArgs,
    TiledPlacementTarget,
};
use koshi_core::compat::SESSION_PROTOCOL;
use koshi_core::discovery::SessionOverview;
use koshi_core::event::RejectReason;
use koshi_core::geometry::{Direction, PaneArea, Point, Size};
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId, TabId};
use koshi_core::key::{BindingModifierFlags, KeyInput};
use koshi_core::mouse::MouseKind;
use koshi_core::notification::NotificationQueue;
use koshi_core::recent_event::RecentEvent;
use koshi_core::redact::REDACTED;
use koshi_layout::placement::PlacedTabLayout;
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::layout::SessionLayout;
use crate::machine_uptime::MachineUptime;
use crate::placement::PanePlacementPreviewTarget;
use crate::wire::{Answer, Envelope, MaybeKnown, WireName, WireVariants};

/// The highest protocol version this build speaks, and the one it uses when
/// the peer speaks it too.
///
/// The value and the rule it follows live in
/// [`koshi_core::compat::SESSION_PROTOCOL`].
pub const PROTOCOL_VERSION: u32 = SESSION_PROTOCOL.maximum_version;

/// The lowest protocol version this build speaks. A peer whose highest is
/// below this one is refused with
/// [`IpcErrorCode::UnsupportedVersion`].
///
/// The floor equals [`PROTOCOL_VERSION`]: this build speaks one version.
/// Raising it drops support for every build below it.
pub const MIN_PROTOCOL_VERSION: u32 = SESSION_PROTOCOL.minimum_version;

/// The version two peers use, given the range each speaks: the highest both
/// have. `None` when the ranges do not overlap.
///
/// Example — a caller speaking 2 to 4 and a build speaking 2 to 2 settle on
/// 2; a caller speaking 5 to 6 and the same build settle on nothing.
#[must_use]
pub fn compute_agreed_protocol_version(
    caller_minimum_protocol_version: u32,
    caller_maximum_protocol_version: u32,
    build_minimum_protocol_version: u32,
    build_maximum_protocol_version: u32,
) -> Option<u32> {
    let highest_protocol_version =
        caller_maximum_protocol_version.min(build_maximum_protocol_version);
    let lowest_protocol_version =
        caller_minimum_protocol_version.max(build_minimum_protocol_version);
    (lowest_protocol_version <= highest_protocol_version).then_some(highest_protocol_version)
}

/// The secret a connection presents to prove it belongs to the user who
/// started this Koshi.
///
/// Each running Koshi generates one and writes it to its
/// [endpoint file](crate::endpoint::EndpointFile) in the private runtime
/// directory.
///
/// The secret leaves this type in two ways, and only two:
///
/// - `Serialize` and [`expose_secret`](Self::expose_secret) write the **real secret**, for
///   the endpoint file and the socket.
///   `serde_json::to_string(&IpcRequestKind::build_hello_request(connection_token))`
///   yields `{"Hello":{"minimum_protocol_version":6,"maximum_protocol_version":6,
///   "connection_token":"k7Qx…","remote_caller":null}}`,
///   secret included.
/// - `Debug` and `Display` write `***`. A token that reaches a log line, a
///   trace, or an error dump reveals nothing.
///
/// Anything describing a request in a log uses the second form, or
/// [`IpcRequestKind::get_request_kind_name`], which carries no payload at all.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConnectionToken(String);

impl ConnectionToken {
    /// Wrap an already-generated secret.
    #[must_use]
    pub fn from_secret(secret: impl Into<String>) -> Self {
        ConnectionToken(secret.into())
    }

    /// Generate a fresh secret: 32 bytes from the operating system's
    /// cryptographic random source, written as 64 lowercase hex characters.
    /// Every generated token has this one length.
    ///
    /// Panics if the operating system's random source fails.
    #[must_use]
    pub fn generate() -> Self {
        let mut random_token_bytes = [0u8; 32];
        getrandom::fill(&mut random_token_bytes)
            .expect("every supported platform provides the system random source");
        ConnectionToken(crate::bytes::format_hex(&random_token_bytes))
    }

    /// The secret itself, as plain text.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Whether the secret is the empty text: the token a session asks another
    /// local user for. Every generated token is 64 characters long.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl PartialEq for ConnectionToken {
    /// Compares two secrets of the same length byte by byte through the last
    /// byte, never stopping at the first mismatch. `subtle` reads each byte's
    /// verdict back through a volatile load, which the compiler may not fold
    /// away.
    ///
    /// Two secrets of different lengths are unequal at once, with no byte
    /// compared. Every generated token has one length, 64 hex characters.
    fn eq(&self, other_token: &Self) -> bool {
        self.0.as_bytes().ct_eq(other_token.0.as_bytes()).into()
    }
}

impl Eq for ConnectionToken {}

impl fmt::Debug for ConnectionToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ConnectionToken({REDACTED})")
    }
}

impl fmt::Display for ConnectionToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(REDACTED)
    }
}

/// Identifies one process image of a session server or a router: the program a
/// process runs from its start, or from its last `exec`. A server that
/// replaces its image answers its next Hello with another id. A server that
/// keeps its image keeps its id, also when it rotates its connection token.
/// The wire form is the bare uuid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProcessImageId(Uuid);

impl ProcessImageId {
    /// Generate a fresh id, a `UUIDv7`.
    #[must_use]
    pub fn generate() -> Self {
        ProcessImageId(Uuid::now_v7())
    }

    /// The id of the process image this code runs in. The first call
    /// generates it, and every call after it in the same image returns that
    /// id.
    #[must_use]
    pub fn get_own() -> Self {
        static OWN_PROCESS_IMAGE_ID: OnceLock<ProcessImageId> = OnceLock::new();
        *OWN_PROCESS_IMAGE_ID.get_or_init(ProcessImageId::generate)
    }
}

/// One message from a caller to a running Koshi.
///
/// The envelope's own fields are fixed: decoding rejects any field it does not
/// know. A misspelled `request_id` is an error.
///
/// `RequestKind` is the request kind. A sender uses `IpcRequest`, where
/// `RequestKind` is [`IpcRequestKind`]. A session server reads every request as
/// an [`IncomingRequest`].
pub type IpcRequest<RequestKind = IpcRequestKind> = Envelope<RequestKind>;

/// A request as a session server reads it, sent as an [`IpcRequest`] or as a
/// [`ClientRequest`]. A kind this build does not have arrives as
/// [`MaybeKnown::Unknown`].
pub type IncomingRequest = ClientRequest<MaybeKnown<IpcRequestKind>>;

/// The longest time between the moment a person types an input and the moment
/// the session takes it.
pub const MAX_INPUT_AGE_DURATION: Duration = Duration::from_secs(30);

/// One request on a connection that serves an attached client: an
/// [`IpcRequest`] with the time the person typed the input it carries.
///
/// The fields are fixed: decoding rejects any field it does not know.
/// `RequestKind` is as [`IpcRequest`] says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientRequest<RequestKind = IpcRequestKind> {
    /// The number of the request. Numbers rise by one from request to request
    /// over every connection of one attachment, and are never used twice.
    pub request_id: u64,
    /// When the person typed the input the request carries
    /// ([`IpcRequestKind::is_typed_input`]), on the uptime clock of the
    /// session's machine. Left off the wire when `None`: the request carries no
    /// input, or the client could not tell the time. The session refuses an
    /// input without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_at: Option<MachineUptime>,
    /// What is being asked.
    pub request_kind: RequestKind,
}

/// The field names [`GraphicsCapabilities`] reads, named in the error for a
/// retired field name.
const GRAPHICS_CAPABILITY_FIELD_NAMES: &[&str] =
    &["supports_kitty", "supports_iterm", "supports_sixel"];

/// Native image protocols the terminal attached to one client proved it can
/// receive.
///
/// Each field defaults to `false`: a client that does not report this record
/// receives placement metadata without pixel transfers. A field this build
/// does not know is ignored. The retired names `kitty`, `iterm` and `sixel`
/// are refused as unknown fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct GraphicsCapabilities {
    /// The terminal answered the Kitty graphics protocol query with `OK`.
    pub supports_kitty: bool,
    /// The terminal advertised the iTerm2 inline-image protocol.
    pub supports_iterm: bool,
    /// The terminal advertised the DEC Sixel protocol.
    pub supports_sixel: bool,
}

enum GraphicsCapabilitiesField {
    SupportsKitty,
    SupportsIterm,
    SupportsSixel,
    RetiredKitty,
    RetiredIterm,
    RetiredSixel,
    Unknown,
}

impl<'de> Deserialize<'de> for GraphicsCapabilitiesField {
    fn deserialize<DeserializerType>(
        deserializer: DeserializerType,
    ) -> Result<Self, DeserializerType::Error>
    where
        DeserializerType: Deserializer<'de>,
    {
        struct GraphicsCapabilitiesFieldVisitor;

        impl<'de> Visitor<'de> for GraphicsCapabilitiesFieldVisitor {
            type Value = GraphicsCapabilitiesField;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a graphics capability field name")
            }

            fn visit_str<ErrorType>(self, field_name: &str) -> Result<Self::Value, ErrorType>
            where
                ErrorType: de::Error,
            {
                Ok(match field_name {
                    "supports_kitty" => GraphicsCapabilitiesField::SupportsKitty,
                    "supports_iterm" => GraphicsCapabilitiesField::SupportsIterm,
                    "supports_sixel" => GraphicsCapabilitiesField::SupportsSixel,
                    "kitty" => GraphicsCapabilitiesField::RetiredKitty,
                    "iterm" => GraphicsCapabilitiesField::RetiredIterm,
                    "sixel" => GraphicsCapabilitiesField::RetiredSixel,
                    _ => GraphicsCapabilitiesField::Unknown,
                })
            }
        }

        deserializer.deserialize_identifier(GraphicsCapabilitiesFieldVisitor)
    }
}

impl<'de> Deserialize<'de> for GraphicsCapabilities {
    fn deserialize<DeserializerType>(
        deserializer: DeserializerType,
    ) -> Result<Self, DeserializerType::Error>
    where
        DeserializerType: Deserializer<'de>,
    {
        struct GraphicsCapabilitiesVisitor;

        impl<'de> Visitor<'de> for GraphicsCapabilitiesVisitor {
            type Value = GraphicsCapabilities;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a graphics capability object")
            }

            fn visit_map<MapType>(
                self,
                mut map_access: MapType,
            ) -> Result<Self::Value, MapType::Error>
            where
                MapType: MapAccess<'de>,
            {
                let mut supports_kitty = None;
                let mut supports_iterm = None;
                let mut supports_sixel = None;

                while let Some(field) = map_access.next_key::<GraphicsCapabilitiesField>()? {
                    match field {
                        GraphicsCapabilitiesField::SupportsKitty => {
                            if supports_kitty.is_some() {
                                return Err(de::Error::duplicate_field("supports_kitty"));
                            }
                            supports_kitty = Some(map_access.next_value()?);
                        }
                        GraphicsCapabilitiesField::SupportsIterm => {
                            if supports_iterm.is_some() {
                                return Err(de::Error::duplicate_field("supports_iterm"));
                            }
                            supports_iterm = Some(map_access.next_value()?);
                        }
                        GraphicsCapabilitiesField::SupportsSixel => {
                            if supports_sixel.is_some() {
                                return Err(de::Error::duplicate_field("supports_sixel"));
                            }
                            supports_sixel = Some(map_access.next_value()?);
                        }
                        GraphicsCapabilitiesField::RetiredKitty => {
                            return Err(de::Error::unknown_field(
                                "kitty",
                                GRAPHICS_CAPABILITY_FIELD_NAMES,
                            ));
                        }
                        GraphicsCapabilitiesField::RetiredIterm => {
                            return Err(de::Error::unknown_field(
                                "iterm",
                                GRAPHICS_CAPABILITY_FIELD_NAMES,
                            ));
                        }
                        GraphicsCapabilitiesField::RetiredSixel => {
                            return Err(de::Error::unknown_field(
                                "sixel",
                                GRAPHICS_CAPABILITY_FIELD_NAMES,
                            ));
                        }
                        GraphicsCapabilitiesField::Unknown => {
                            let _: IgnoredAny = map_access.next_value()?;
                        }
                    }
                }

                Ok(GraphicsCapabilities {
                    supports_kitty: supports_kitty.unwrap_or(false),
                    supports_iterm: supports_iterm.unwrap_or(false),
                    supports_sixel: supports_sixel.unwrap_or(false),
                })
            }
        }

        deserializer.deserialize_map(GraphicsCapabilitiesVisitor)
    }
}

impl GraphicsCapabilities {
    /// Return whether at least one native image protocol was proved.
    #[must_use]
    pub const fn has_native_image_protocol(self) -> bool {
        self.supports_kitty || self.supports_iterm || self.supports_sixel
    }

    /// Return whether the terminal proved no native image protocol.
    fn is_empty(&self) -> bool {
        !self.has_native_image_protocol()
    }
}

/// What the person at an attached terminal lets the session do on that terminal's machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerConsent {
    /// Whether a program in a pane may act on the terminal's machine: the
    /// `allow-remote-actions` key of the `remote-server` block of this server.
    /// `false` on a local attach.
    pub can_server_act_on_viewer: bool,
    /// Whether a port a pane program listens on may be forwarded to this
    /// machine by itself: the `auto-forward-ports` key of the
    /// `remote-server` block of this server, with
    /// `can_server_act_on_viewer`. `false` on a local attach.
    pub should_auto_forward_ports: bool,
    /// Whether a copy that a program in a pane makes reaches the terminal's
    /// clipboard: the `allow-clipboard-writes` key of the `remote-server`
    /// block of this server. `true` on a local attach.
    pub can_server_write_clipboard: bool,
    /// Whether a program's desktop notification may reach the terminal app:
    /// the `system-notifications` key of the `notifications` block.
    pub should_show_system_notifications: bool,
}

/// What a request asks for.
///
/// On a connection already serving an attached client's event stream,
/// [`Keyboard`](Self::Keyboard), [`Resize`](Self::Resize),
/// [`Paste`](Self::Paste) and [`SubmitCommand`](Self::SubmitCommand) are
/// answered by the next painted update, not by an [`IpcResponse`]. A rejected
/// `SubmitCommand` whose source is the client's key binding is also answered
/// by one [`SessionEvent::CommandRejected`](crate::event::SessionEvent::CommandRejected),
/// unless its target is a direction or the next or previous floating pane
/// and it found none. A client whose queue is full reads that rejection in
/// the next [`SessionEvent::Resync`](crate::event::SessionEvent::Resync)
/// instead.
///
/// Each [`Mouse`](Self::Mouse) or [`NumberedMouse`](Self::NumberedMouse) receives exactly one
/// [`SessionEvent::MouseAnswer`](crate::event::SessionEvent::MouseAnswer)
/// carrying that request's `request_id`, always — including when the round
/// produced nothing to report, where the answer's list is empty. The viewer
/// moves its drag anchor over the cells the session took from that answer.
///
/// A field this build does not know is ignored. A peer that adds one still
/// decodes here.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequestKind {
    /// Opens the connection: names the protocol versions the caller speaks and
    /// presents the token. Sent before any other kind.
    ///
    /// The two versions are a range, lowest and highest. The server answers
    /// with the highest version both sides speak, or refuses when the ranges
    /// do not overlap.
    ///
    /// A second Hello on an open connection is checked and answered the same
    /// way. It settles the connection's version again from its own range, and
    /// the `remote_caller` of the first accepted Hello that carried one stays
    /// the connection's caller from then on.
    Hello {
        /// The lowest protocol version the caller speaks.
        minimum_protocol_version: u32,
        /// The highest protocol version the caller speaks.
        maximum_protocol_version: u32,
        /// The secret read from the endpoint file.
        connection_token: ConnectionToken,
        /// The caller on another machine that the connection this Hello opens
        /// carries. The router sets it on the local connection it opens for a
        /// remote caller, and it is `None` on every other connection. It
        /// changes nothing about whether the Hello is accepted. A session
        /// records it only from a Hello that presented the session owner's
        /// token ([`Handshake`](crate::handshake::Handshake)): it gives every
        /// client attached on this connection the origin
        /// [`ClientOrigin::Remote`]
        /// and the label
        /// [`resolve_client_label`](koshi_core::client::resolve_client_label)
        /// makes from `granted_identity`.
        remote_caller: Option<RemoteCaller>,
    },
    /// Join the session as a viewing client: the server mints the client,
    /// subscribes it to the session's event stream, and answers with
    /// [`IpcResult::Attached`].
    ///
    /// The caller names no identity of its own. Who the client is, what it may
    /// do, and what it is called are all decided by the server.
    Attach {
        /// The caller's terminal size in cells, which the server records as
        /// the client's viewport.
        viewport_size: Size,
        /// The client record to come back as, named by a caller re-attaching
        /// after the session replaced its own process image. The server hands
        /// that record back when the swap carried it and no attach has claimed
        /// it since, the tab that record was viewing still exists, and
        /// `resume_token` is the token that record's last attach minted, or the
        /// token that attach presented before its client sent
        /// [`AttachAnswerReceived`](Self::AttachAnswerReceived). The server
        /// mints a fresh client in every other case. `None` on a first attach.
        resume_client_id: Option<ClientId>,
        /// The token the session handed this caller at its last attach,
        /// presented to get that attach's view back: the active tab, the
        /// focused pane of each tab, the zoomed pane of each tab, the scroll
        /// offset of each pane, and the view of the floating panes. `None` on a
        /// first attach. A token the session does not hold, and a token older
        /// than 24 hours, attach with a fresh view instead of failing. A token
        /// minted for a client that is still attached, or for a record that
        /// came across a swap and still waits for its client, takes that
        /// client's view over, and the session removes that client. A token
        /// that took back a view or claimed a record stays good for the client
        /// this attach makes until that client sends
        /// [`AttachAnswerReceived`](Self::AttachAnswerReceived): an `Attach`
        /// that presents it again after the answer was lost takes back that
        /// client's view.
        resume_token: Option<ConnectionToken>,
        /// The pane region the caller draws the tab's panes in, which the
        /// server records on the client. Absent, the server sizes the
        /// client as its viewport minus two rows.
        pane_area: Option<PaneArea>,
        /// Whether the caller can move its view over a pane that is larger
        /// than its content rect. The PTY of a pane takes the smallest content
        /// rect of the clients that draw it and send `false`; while every
        /// client that draws it sends `true`, the smallest of those.
        can_pan_panes: bool,
        /// The native image protocols the caller's terminal proved it can
        /// receive. Left off the wire when it proved none; absent, it reads as
        /// none.
        #[serde(default, skip_serializing_if = "GraphicsCapabilities::is_empty")]
        graphics_capabilities: GraphicsCapabilities,
        /// The cell dimensions measured by this terminal before the attach,
        /// or `None` when the terminal has no usable measurement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cell_size: Option<koshi_core::geometry::PixelCellSize>,
        /// The client's link timeout, in milliseconds. Once the client is
        /// attached, the session writes it a
        /// [`SessionEvent::Pong`](crate::event::SessionEvent::Pong) whenever
        /// it has written it nothing for a third of this value. `None` writes
        /// no `Pong`. A value below `1000` is refused with
        /// [`IpcErrorCode::RequestFailed`]. A client on another machine sends
        /// its `remote-link-timeout-ms` and [`Ping`](Self::Ping) requests; a
        /// client on this machine sends `None`. Left off the wire when `None`;
        /// absent, it reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_timeout_ms: Option<u32>,
        /// The most frames a second the session sends this client, the
        /// client's `max-frames-per-second`. The session sends the client a
        /// frame at most once per second divided by this value, and the frame
        /// after the client's own key, paste or mouse event goes without that
        /// wait. A value outside `30..=120` is refused with
        /// [`IpcErrorCode::RequestFailed`].
        max_frames_per_second: u16,
        /// The placement target the client previews
        /// ([`SetPanePlacementPreview`](Self::SetPanePlacementPreview)),
        /// named before the client's first frame: that frame and each frame
        /// after it carry the target's preview. `None` names no target.
        placement_preview_target: Option<PanePlacementPreviewTarget>,
        /// The input fields of the newest frame the caller painted on an
        /// earlier connection to this session, which its screen still shows.
        /// `None` on a first attach. The client's
        /// [`FrameClient::input_pane_moved_by_others_count`](crate::frame::FrameClient::input_pane_moved_by_others_count)
        /// starts at the view's count, plus `1` when the view's typed pane is
        /// not the pane that takes the client's input once the attach is
        /// done. Its
        /// [`FrameClient::dropped_input_request_count`](crate::frame::FrameClient::dropped_input_request_count)
        /// starts at the view's dropped count. A first attach starts both at
        /// `0`.
        ///
        /// Example: the screen showed pane 3 with move count `4`, and during a
        /// restart another client closed pane 3. The attach after the restart
        /// names pane 3 and count `4`. Pane 4 takes the input, the count
        /// starts at `5`, and the keys held through the restart, tagged `4`,
        /// reach no pane.
        #[serde(deserialize_with = "Option::deserialize")]
        painted_input_view: Option<PaintedInputView>,
        /// Whether the caller keeps its keys in one of its local input modes
        /// ([`SetViewerLocalInputMode`](Self::SetViewerLocalInputMode)) as it
        /// attaches. `false` on a first attach.
        is_viewer_local_input_mode_on: bool,
        /// What the caller lets this server do on the caller's machine, as
        /// it attaches ([`SetViewerConsent`](Self::SetViewerConsent)).
        viewer_consent: ViewerConsent,
    },
    /// The keyboard events an attached client sends for the pane it is typing
    /// into, from one read of its terminal: its keymap bound nothing to each
    /// event, or no chord could name it.
    ///
    /// Each event carries every field the client's terminal reported, a
    /// release and a key no keybinding can name included. The session decides
    /// what reaches the pane, and writes the bytes of every event to the pane
    /// in one write, or writes none of them. Typing `é` and `-` in one read
    /// sends both events in one request, and the pane reads `C3 A9 2D` from
    /// one write.
    ///
    /// A request whose `painted_input_pane_moved_by_others_count` is below the
    /// client's count at the session
    /// ([`FrameClient::input_pane_moved_by_others_count`](crate::frame::FrameClient::input_pane_moved_by_others_count))
    /// reaches no pane: the session drops it whole and adds one to the
    /// client's [`FrameClient::dropped_input_request_count`](crate::frame::FrameClient::dropped_input_request_count).
    Keyboard {
        /// The keyboard events the client read from its terminal, oldest
        /// first.
        key_inputs: Vec<KeyInput>,
        /// The `input_pane_moved_by_others_count` of the newest frame the
        /// client wrote to its terminal before it read the input's first byte,
        /// `0` before its first frame.
        painted_input_pane_moved_by_others_count: u64,
    },
    /// The attached client's terminal changed size.
    Resize {
        /// The client's new terminal size in cells.
        viewport_size: Size,
        /// The pane region the client draws the tab's panes in at the new
        /// size; `None` replaces any earlier report.
        pane_area: Option<PaneArea>,
        /// Whether the client can move its view over a pane that is larger
        /// than its content rect, as [`Attach`](Self::Attach) states. It
        /// replaces the client's earlier value.
        can_pan_panes: bool,
        /// The cell dimensions measured for this resized viewport, or `None`
        /// to clear the client's previous measurement until a reply arrives.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cell_size: Option<koshi_core::geometry::PixelCellSize>,
    },
    /// The attached client measured the pixel dimensions of one terminal cell.
    CellSize {
        /// The nonzero pixel dimensions of one cell.
        cell_size: koshi_core::geometry::PixelCellSize,
    },
    /// Text the attached client's outer terminal pasted, for the pane it is
    /// typing into. Carried whole: no character of it fires a keybinding.
    /// Dropped whole by the rule [`Keyboard`](Self::Keyboard) states.
    Paste {
        /// The pasted text, exactly as the client's terminal delivered it.
        pasted_text: String,
        /// The `input_pane_moved_by_others_count` of the newest frame the
        /// client wrote to its terminal before it read the input's first byte,
        /// `0` before its first frame.
        painted_input_pane_moved_by_others_count: u64,
        /// The client's one-based number for this paste, if numbered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_sequence: Option<NonZeroU64>,
    },
    /// One round of mouse actions the attached client decided, in the order
    /// the session must run them. A round is what the viewer accumulated for
    /// one host mouse event. It carries one `request_id` and receives one
    /// answer.
    Mouse(Vec<WireMouseAction>),
    /// One mouse round with the client's input number.
    NumberedMouse {
        /// The actions of one host mouse event, in execution order.
        actions: Vec<WireMouseAction>,
        /// The client's one-based number for this round.
        input_sequence: NonZeroU64,
    },
    /// Dispatch a command against the session.
    SubmitCommand {
        /// The command, its id and its source.
        command_envelope: Box<CommandEnvelope>,
        /// The action the attached client's key fired to build the command,
        /// with the move count of the frame the key was typed against, or
        /// `None` when no key fired it. A message without `fired_action` is
        /// refused.
        #[serde(deserialize_with = "Option::deserialize")]
        fired_action: Option<FiredAction>,
    },
    /// Ask the session to describe itself in full. The caller narrows the
    /// answer to the query it was asked.
    Discovery,
    /// Ask the session to describe its layout: each tab's split tree, and the
    /// rectangles each viewing client solves it to.
    Layout {
        /// The one tab to describe, or every tab when absent.
        tab_id: Option<TabId>,
    },
    /// Name the placement target whose preview rides this client's painted
    /// updates, or stop the preview with `None`. Nothing answers it. Each
    /// painted update after it carries the target's preview whenever the
    /// preview differs from the one the client holds
    /// ([`painted_update`](crate::painted_update)). On a connection with no
    /// attached client, it closes the connection.
    SetPanePlacementPreview {
        /// The pane and the destination tab the client previews.
        placement_target: Option<PanePlacementPreviewTarget>,
    },
    /// Say whether the client keeps its keys in one of its local input modes:
    /// the floating pane tray, the notification center, pane placement mode,
    /// the pane move chooser, or floating pane move mode. While it does, every
    /// other client's frame names no pane for it
    /// ([`FramePeer::typed_pane_id`](crate::frame::FramePeer::typed_pane_id)).
    /// A key or paste it sends still reaches its pane, and every other
    /// client's next frame lists that pane for it
    /// ([`FramePeer::recent_input_pane_ids`](crate::frame::FramePeer::recent_input_pane_ids)).
    /// Nothing answers it. On a connection with no attached client, it closes
    /// the connection.
    SetViewerLocalInputMode {
        /// Whether the client keeps its keys in a local input mode.
        is_viewer_local_input_mode_on: bool,
    },
    /// Say what the session may do on this client's machine, changed after
    /// the attach. Nothing answers it. On a connection with no attached
    /// client, it closes the connection.
    SetViewerConsent {
        /// What the client lets the session do on its machine.
        viewer_consent: ViewerConsent,
    },
    /// Say whether the terminal the client runs in has keyboard focus, as that
    /// terminal last reported it: `CSI I` gives `true`, `CSI O` gives
    /// `false`. The client sends it after each attach once its terminal
    /// reported focus, and after each change. Nothing answers it. On a
    /// connection with no attached client, it closes the connection.
    TerminalFocus {
        /// Whether the client's terminal has keyboard focus.
        is_terminal_focused: bool,
    },
    /// Confirm one tiled pane placement that the client previews. The session
    /// solves the destination tab as the placement leaves it, for this client,
    /// and runs the placement only when that layout equals
    /// `expected_placed_tab_layout`. A frame naming `command_id` as its
    /// client's `last_applied_placement_command_id` shows the placement. A
    /// refused placement is answered with `CommandRejected` naming
    /// `command_id`. On a connection with no attached client, it closes the
    /// connection.
    ConfirmPanePlacement {
        /// The id the client chose for the placement.
        command_id: CommandId,
        /// The pane being placed.
        source_pane_id: PaneId,
        /// Where the pane goes.
        placement_target: TiledPlacementTarget,
        /// The destination tab as the client draws it after the placement.
        expected_placed_tab_layout: PlacedTabLayout,
        /// The action the client's key fired to confirm, with the move count
        /// of the frame the key was typed against, or `None` when a mouse drop
        /// confirmed. A key confirmation whose move count is below the
        /// client's move count in the session is refused with
        /// [`RejectReason::ViewChanged`]. The session names the action in
        /// the `CommandRejected` it sends for a refused placement. A message
        /// without `fired_action` is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        fired_action: Option<FiredAction>,
    },
    /// Ask the session for the events it published most recently, newest last.
    /// The answer holds each event's name and the ids it named, and no payload
    /// content of any kind.
    RecentEvents,
    /// Restart the session server: it sends its answer, then replaces its own
    /// process image with the binary at the path it started from. Every pane,
    /// its child process, its terminal and its scrollback stay as they are.
    /// Each attached client attaches again and finds the session it left.
    Restart,
    /// The caller sends nothing more on this connection. The session serves
    /// every request that arrived before it, then closes the connection. No
    /// answer comes back.
    ///
    /// An attached client sends it when it reads
    /// [`SessionEvent::Restarting`](crate::event::SessionEvent::Restarting),
    /// when it leaves a dropped link to dial the session again, when its
    /// terminal goes away, and when the session moves it to another session.
    /// A link that a rejoin opens after the quit keybinding or the terminal
    /// going away ended the client gets it with `is_returning` `true`, and so
    /// does the first link of a terminal that cannot be set up. Requests
    /// arrive in the order the caller queued them.
    Leaving {
        /// Whether the client attaches again. `true` keeps the session running
        /// when that client was its last one. `false` lets
        /// `auto-close-session` end a session that the client leaves with no
        /// client. A connection that ends with no `Leaving` counts as `true`
        /// when it came from another machine. A connection on this machine
        /// counts as `true` when it ends before its first request after an
        /// `Attach` that names `resume_client_id`, and as `false` otherwise.
        is_returning: bool,
    },
    /// A heartbeat from an attached client. The session reads it and drops it,
    /// and nothing answers it. A client on another machine sends one every
    /// third of its link timeout while it waits for the answer to its
    /// `Attach`, and goes on sending one every third of its link timeout once
    /// it has joined. On a connection with no attached client, a `Ping`
    /// closes the connection, unless a request waits there for its
    /// [`Commit`](Self::Commit): then the session reads the `Ping` and drops
    /// it.
    Ping,
    /// An attached client asks how long a round trip to the session takes, and
    /// for the uptime of the session's machine. The session answers with one
    /// [`SessionEvent::RoundTripAnswer`](crate::event::SessionEvent::RoundTripAnswer)
    /// that carries this request's `request_id`. A request that arrives before
    /// the session wrote the answer to an earlier one takes its place. On a
    /// connection with no attached client, it closes the connection.
    MeasureRoundTrip,
    /// The attached client read that the session refused its input, and dropped
    /// each input it had sent and the session had not taken. The session takes
    /// the input that follows this request. A count that is not the client's
    /// current
    /// [`FrameClient::input_refusal_count`](crate::frame::FrameClient::input_refusal_count)
    /// changes nothing. Nothing answers it. On a connection with no attached
    /// client, it closes the connection.
    AcceptInputAfterRefusal {
        /// The refusal the client read.
        input_refusal_count: u64,
    },
    /// The attached client read the [`IpcResult::Attached`] answer to its
    /// `Attach`. The client sends it as its first request after that answer,
    /// on every attach. The session then stops taking the `resume_token` the
    /// `Attach` presented as this client's, and posts the arrival notice the
    /// client still owes the other clients, if any. Nothing answers it. On a connection with no
    /// attached client, it closes the connection.
    AttachAnswerReceived,
    /// The attached client painted after it applied the painted update
    /// numbered `update_sequence`, and that update is the last one it applied.
    /// The client sends it after each paint, and nothing answers it. The
    /// session sends that client a new painted update while the bytes it sent
    /// after the reported update stay within the client's byte window. A
    /// report of an update the session has not sent closes the connection. On
    /// a connection with no attached client, a `PaintedUpdate` closes the
    /// connection.
    PaintedUpdate {
        /// The number of the last painted update the client applied.
        update_sequence: u64,
    },
    /// One part of a clipboard copy that a stand-in clipboard tool in a pane
    /// sends before the last part, which goes as
    /// [`ClipboardCopy`](Self::ClipboardCopy).
    ///
    /// The session holds the part on this connection and answers
    /// [`IpcResult::ClipboardCopyPartTaken`] while every byte it holds stays
    /// within `max-copy-bytes`. A part that takes the held bytes past
    /// `max-copy-bytes`, or a session with `pane-clipboard-writes` off, gets
    /// [`IpcResult::ClipboardCopyRefused`], and the session drops every byte
    /// it held.
    ///
    /// The session refuses it with [`IpcErrorCode::RequestFailed`] on a
    /// connection from another machine or from another user of this machine.
    ClipboardCopyPart {
        /// The bytes of this part, at most
        /// [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`]. Written as one base64
        /// string: the two bytes `[104, 105]` are `"aGk="`.
        #[serde(with = "crate::bytes")]
        copied_bytes: Vec<u8>,
    },
    /// The last part of a clipboard copy that a stand-in clipboard tool in
    /// `pane_id` makes, which can be empty. The copy is every part this
    /// connection sent as [`ClipboardCopyPart`](Self::ClipboardCopyPart)
    /// since its last answered copy, then these bytes.
    ///
    /// It travels inside a [`Prepare`](Self::Prepare), and the
    /// [`Commit`](Self::Commit) that runs it is answered with
    /// [`IpcResult::ClipboardCopyRouted`] when the copy was routed, or
    /// [`IpcResult::ClipboardCopyRefused`] with the reason when it was not.
    /// The copy goes to the pane's operator, or, with no operator, to the one
    /// client attached to the pane's session when the session holds exactly
    /// one. A recipient on another machine takes the copy as a
    /// [`SessionEvent::ClipboardCopyRequested`](crate::event::SessionEvent::ClipboardCopyRequested).
    /// A recipient on this machine takes the copy the same way when the
    /// stand-in found no real clipboard tool, and through the real clipboard
    /// tool that the stand-in runs when it found one. That real-tool copy is
    /// answered with `is_copy_taken_by_terminal` `false`.
    /// The operator is the client whose key, pasted text, mouse button press,
    /// or key-binding write last reached the pane.
    ///
    /// `is_copy_taken_by_terminal` is `true` when the copy waits for the
    /// recipient's connection. [`ClipboardCopyRefusal`] names every case where
    /// no copy is routed.
    ///
    /// The session refuses it with [`IpcErrorCode::RequestFailed`] on a
    /// connection from another machine or from another user of this machine.
    ClipboardCopy {
        /// The pane the stand-in clipboard tool runs in, read from its
        /// `KOSHI_PANE_ID`.
        pane_id: PaneId,
        /// The `OSC 52` targets the tool names, such as `c` for the clipboard
        /// and `p` for the primary selection. The session keeps each of `c`,
        /// `p`, `q`, `s` and `0` to `7` once and removes every other byte.
        clipboard_targets: ClipboardTargets,
        /// The bytes of the last part, at most
        /// [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`]. Written as one base64
        /// string.
        #[serde(with = "crate::bytes")]
        copied_bytes: Vec<u8>,
        /// Whether the stand-in found a real clipboard tool on this machine.
        has_local_clipboard_tool: bool,
    },
    /// Run `action_reference`, a viewer-local action, in one attached client,
    /// as that client's key would run it. Sent by `koshi actions run` on a
    /// connection with no attached client, inside a [`Prepare`](Self::Prepare).
    ///
    /// The session checks the session, the source pane and the client as it
    /// checks a command, then puts one
    /// [`SessionEvent::ClientActionRequested`](crate::event::SessionEvent::ClientActionRequested)
    /// on that client's queue. The [`Commit`](Self::Commit) is answered with
    /// [`IpcResult::CommandResult`] for `command_id`: `Ok` once the client
    /// ran the action, `Rejected` with the cause otherwise. Example: with
    /// alice and bob attached, `core:toggle-notification-center` naming alice
    /// opens alice's notification center, and bob's view does not change.
    ///
    /// On a connection that carries an attached client's event stream, it
    /// ends the reading loop.
    RunClientAction {
        /// The id the answer's [`CommandResult`] names.
        command_id: CommandId,
        /// Who asks. The session sets it from the connection, as it sets a
        /// `SubmitCommand`'s source. An external CLI names the client in
        /// `target_client_id`; an in-session CLI acts for its pane's client.
        command_source: CommandSource,
        /// The action to run, such as `core:toggle-notification-center`.
        action_reference: ActionReference,
    },
    /// The attached client's answer to the
    /// [`SessionEvent::ClientActionRequested`](crate::event::SessionEvent::ClientActionRequested)
    /// numbered `client_action_request_id`: it ran the action, or `refusal`
    /// says why it did not. Nothing answers it. The session drops an answer
    /// to a request that does not wait, and an answer from a client the
    /// request was not sent to.
    ///
    /// On a connection with no attached client, it closes the connection.
    ClientActionAnswer {
        /// The number the request carried.
        client_action_request_id: u64,
        /// `None` when the client ran the action. A message without `refusal`
        /// is refused.
        #[serde(deserialize_with = "Option::deserialize")]
        refusal: Option<ClientActionRefusal>,
    },
    /// Ask the receiving terminal of `pane_id`, the attached terminal
    /// that last typed in the pane, to start one forward on its machine.
    /// The session puts the start on that terminal's queue and answers
    /// [`IpcResult::ForwardStarted`] or [`IpcResult::ForwardRefused`]
    /// once the terminal answers, its link drops, it leaves, or the
    /// session ends. A caller on another machine or from another user
    /// of this machine is refused.
    ///
    /// On a connection that carries an attached client's event stream,
    /// it ends the reading loop.
    StartForward {
        /// The pane the forward is started for.
        pane_id: PaneId,
        /// Which machine listens.
        direction: crate::forward_stream::ForwardDirection,
        /// The listen end to start.
        listen_end: crate::forward_stream::ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: crate::forward_stream::ForwardConnectEnd,
    },
    /// The receiving terminal's answer to a `StartForward`: it started
    /// the forward, or `outcome` says why it did not. Nothing answers
    /// it. The session drops an answer to a request that does not wait,
    /// and an answer from a client the request was not sent to.
    ///
    /// On a connection with no attached client, it closes the
    /// connection.
    ForwardStartAnswer {
        /// The number the start carried.
        forward_start_request_id: u64,
        /// What the terminal settled on.
        outcome: ForwardStartOutcome,
    },
    /// Name the pane, receiving client and ordered targets of an open request.
    OpenOnViewer {
        /// The pane whose receiving terminal handles the request.
        pane_id: PaneId,
        /// The explicit receiving client, when the caller named one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receiving_client_id: Option<ClientId>,
        /// The viewer targets in the order they open.
        #[serde(deserialize_with = "deserialize_viewer_open_targets")]
        targets: Vec<ViewerOpenTarget>,
        /// How the viewer opens each target.
        options: ViewerOpenOptions,
    },
    /// The receiving terminal's answer to one numbered open request.
    OpenOnViewerAnswer {
        /// The number the request carried.
        open_on_viewer_request_id: u64,
        /// What the terminal settled on.
        outcome: ViewerOpenOutcome,
    },
    /// Ask the receiving terminal of `pane_id` to read its clipboard.
    ClipboardRead {
        /// The pane whose receiving terminal reads the clipboard.
        pane_id: PaneId,
        /// The OSC 52 clipboard targets the pane requests. Empty names the
        /// clipboard.
        clipboard_targets: ClipboardTargets,
        /// Whether the caller is a clipboard read stand-in that prints the
        /// text the session kept after the last pane copy when the receiving
        /// terminal refuses or cannot receive.
        is_read_stand_in: bool,
    },
    /// The receiving terminal's answer to one numbered clipboard request.
    ClipboardReadAnswer {
        /// The number the request carried.
        clipboard_read_request_id: u64,
        /// The clipboard text, or the typed refusal.
        outcome: ClipboardReadOutcome,
    },
    /// The receiving terminal accepts or refuses one viewer socket stream.
    ViewerSocketAnswer {
        /// The number the request carried.
        viewer_socket_request_id: u64,
        /// Whether the terminal opened its local socket for this stream.
        is_accepted: bool,
    },
    /// Find the link at one cell of `pane_id`'s text. The session answers with
    /// one [`SessionEvent::PaneLinkFound`](crate::event::SessionEvent::PaneLinkFound)
    /// that carries this request's `request_id`.
    ///
    /// On a connection with no attached client, it closes the
    /// connection.
    FindPaneLink {
        /// The pane to inspect.
        pane_id: PaneId,
        /// The absolute row of the cell, counted as
        /// [`GridPosition::row_index`](koshi_core::command::GridPosition::row_index)
        /// counts it: new output does not change the row that a line has.
        line_index: u64,
        /// The zero-based column of the cell within the row.
        column_index: u16,
    },
    /// Ask which TCP ports the processes under `pane_id` listen on.
    /// The session answers [`IpcResult::PaneListeningPorts`], or
    /// [`IpcResult::ForwardRefused`] with
    /// [`format_no_such_pane_message`] when it holds no such pane. A
    /// caller from another user of this machine, or from another machine
    /// without a whole-machine grant, is refused.
    ListPaneListeningPorts {
        /// The pane to ask about.
        pane_id: PaneId,
    },
    /// Hand the session a request to hold until the caller sends
    /// [`Commit`](Self::Commit). The session runs the held request only on
    /// that `Commit`. A caller that gives up before it sends the `Commit` knows
    /// that the request never runs.
    ///
    /// The held request is a [`SubmitCommand`](Self::SubmitCommand), a
    /// [`RunClientAction`](Self::RunClientAction), an
    /// [`Attach`](Self::Attach), a [`ClipboardCopy`](Self::ClipboardCopy) or a
    /// [`Restart`](Self::Restart).
    /// Every other kind is refused with [`IpcErrorCode::RequestFailed`], and
    /// nothing is held.
    ///
    /// The session answers [`IpcResult::Prepared`] once its dispatcher has
    /// answered for the request. A `ClipboardCopy` whose session does not
    /// allow the copy is answered at once with
    /// [`IpcResult::ClipboardCopyRefused`], and nothing is held: copies are
    /// not allowed, or the copy passes `max-copy-bytes`. The session routes an
    /// accepted `ClipboardCopy` on `Commit`: it answers
    /// [`IpcResult::ClipboardCopyRouted`] when the copy waits for the
    /// recipient's connection, with `is_copy_taken_by_terminal` `false` when a
    /// local stand-in with a real clipboard tool takes the copy, or
    /// [`IpcResult::ClipboardCopyRefused`] when no recipient takes it. A
    /// `ClipboardCopy` from another machine or from another user of this
    /// machine is refused as it is without `Prepare`.
    ///
    /// The session drops the held request, and every clipboard part the
    /// connection holds, when the connection ends and when the next request
    /// is anything but a `Commit`, a [`Ping`](Self::Ping) or a
    /// [`Hello`](Self::Hello). A frame that does not decode and a kind this
    /// build does not have leave it in place too.
    ///
    /// A `SubmitCommand`, a `RunClientAction`, an `Attach`, a `ClipboardCopy`
    /// or a `Restart` that arrives on its own, with no `Prepare`, is refused with
    /// [`IpcErrorCode::RequestFailed`] and does not run. On a connection that
    /// already carries an attached client's event stream, a `SubmitCommand`
    /// runs as it arrives.
    ///
    /// Example: `Prepare(SubmitCommand(Quit))`, answered `Prepared`, then a
    /// closed connection: the session never quits.
    Prepare(Box<IpcRequestKind>),
    /// Open an upload, or resume one, on this connection: the session makes
    /// the staging folder for `upload_id`, checks the names and the free
    /// space, and answers [`IpcResult::UploadOpened`] with the bytes each
    /// entry already holds, [`IpcResult::UploadAlreadyFinished`] for an upload
    /// that finished on an earlier connection, or
    /// [`IpcResult::UploadRefused`]. After
    /// `UploadOpened`, the connection carries this upload alone: chunk frames
    /// and [`TransferSenderFrame`](crate::transfer::TransferSenderFrame)s from
    /// the caller, and
    /// [`TransferReceiverFrame`](crate::transfer::TransferReceiverFrame)s from the
    /// session. After `UploadAlreadyFinished` or `UploadRefused`, the session
    /// closes the connection.
    ///
    /// The session takes it from a caller on this machine, from a caller on
    /// another machine whose grant reaches the whole machine, and from a
    /// caller on another machine whose transfer ticket names a client
    /// attached to this session. Every other caller gets
    /// [`UploadRefusal::NotAllowed`].
    ///
    /// The same `upload_id` again resumes the upload, under the credential
    /// that started it: the grant's token hash, or the account of this machine.
    OpenUpload {
        /// The id the caller made for this upload: 256 random bits.
        upload_id: TransferId,
        /// The files and folders, parents before their children.
        transfer_entries: Vec<TransferEntry>,
        /// The sum of the entries' byte counts.
        total_byte_count: u64,
        /// The caller's link timeout in milliseconds: its `remote-link-timeout-ms`
        /// on a connection to another machine, and `None` on this machine. After
        /// this request, both sides read past every keepalive frame on the
        /// connection, and with a value each side writes one when it has
        /// written nothing for a third of it and still waits for the other
        /// side or finishes steps of its work
        /// ([`FrameWriter::start_keepalive`](crate::transport::FrameWriter::start_keepalive)).
        /// A value below `1000` is refused with [`IpcErrorCode::RequestFailed`].
        #[serde(deserialize_with = "Option::deserialize")]
        link_timeout_ms: Option<u32>,
    },
    /// Offer the files and folders at `source_paths` to one attached
    /// terminal of this session, for the pane `pane_id`. It travels inside a
    /// [`Prepare`](Self::Prepare), and the session takes it only from the
    /// account that runs the session, on this machine.
    ///
    /// The session walks the paths, picks the receiving terminal, puts
    /// [`SessionEvent::DownloadOffered`](crate::event::SessionEvent::DownloadOffered)
    /// on that terminal's queue, and answers [`IpcResult::DownloadOffered`],
    /// [`IpcResult::DownloadAlreadyHere`] or [`IpcResult::DownloadRefused`].
    /// After `DownloadOffered`, the connection carries this offer alone: the
    /// session writes
    /// [`DownloadOfferUpdate`](crate::transfer::DownloadOfferUpdate) frames,
    /// and the caller writes nothing. A connection that ends withdraws the
    /// offer.
    ///
    /// The same `download_id` again binds the caller to the offer of that id,
    /// such as an offer that a session restart kept.
    OfferDownload {
        /// The id the caller made for this offer: 256 random bits.
        download_id: TransferId,
        /// The pane the caller runs in.
        pane_id: PaneId,
        /// The absolute paths of the files and folders to offer, in the order
        /// the caller named them.
        source_paths: Vec<String>,
        /// The terminal `--client` names, or `None` to let the session pick
        /// the terminal.
        #[serde(deserialize_with = "Option::deserialize")]
        receiving_client_id: Option<ClientId>,
    },
    /// Open the download of an offer on this connection, or resume it: the
    /// caller is the terminal the offer was made to, on a transfer connection
    /// whose transfer ticket names it. The session answers
    /// [`IpcResult::DownloadOpened`] or [`IpcResult::DownloadRefused`]. After
    /// `DownloadOpened`, the connection carries this download alone: chunk
    /// frames and [`TransferSenderFrame`](crate::transfer::TransferSenderFrame)s
    /// from the session, and
    /// [`TransferReceiverFrame`](crate::transfer::TransferReceiverFrame)s from
    /// the caller. After `DownloadRefused` or an error answer, the session
    /// closes the connection.
    OpenDownload {
        /// The id of the offer.
        download_id: TransferId,
        /// The bytes the caller holds of each entry, in entry order, or empty
        /// for a download that starts from byte `0`.
        held_byte_count_by_entry: Vec<u64>,
        /// The caller's link timeout in milliseconds: its `remote-link-timeout-ms`
        /// on a connection to another machine, and `None` on this machine. After
        /// this request, both sides read past every keepalive frame on the
        /// connection, and with a value each side writes one when it has
        /// written nothing for a third of it and still waits for the other
        /// side or finishes steps of its work
        /// ([`FrameWriter::start_keepalive`](crate::transport::FrameWriter::start_keepalive)).
        /// A value below `1000` is refused with [`IpcErrorCode::RequestFailed`].
        #[serde(deserialize_with = "Option::deserialize")]
        link_timeout_ms: Option<u32>,
    },
    /// Decline the offer `download_id`, on the attached connection of the
    /// terminal it was made to. The session ends the offer, and nothing
    /// answers.
    DeclineDownload {
        /// The id of the offer.
        download_id: TransferId,
        /// Why this terminal cannot receive the offer, or `None` when the
        /// person declined it. The offer ends `Failed` with this failure, or
        /// `Declined` for `None`.
        receive_failure: Option<TransferFailure>,
    },
    /// Download the files and folders at `remote_paths` on this connection: a
    /// connection the router bridged for a caller whose grant reaches the
    /// whole machine. A relative path starts at the home folder of the
    /// account that runs the session.
    ///
    /// 1. The session answers [`IpcResult::DownloadListed`] or
    ///    [`IpcResult::DownloadRefused`].
    /// 2. After `DownloadListed`, the caller writes
    ///    [`TransferReceiverFrame::HeldPrefixes`](crate::transfer::TransferReceiverFrame::HeldPrefixes):
    ///    what it holds of each file from an earlier run.
    /// 3. The session writes
    ///    [`TransferSenderFrame::HeldBytesAccepted`](crate::transfer::TransferSenderFrame::HeldBytesAccepted),
    ///    then sends the bytes as for `OpenDownload`.
    ///
    /// After `DownloadRefused`, the session closes the connection.
    RequestDownload {
        /// The id the caller made for this download: 256 random bits.
        download_id: TransferId,
        /// The paths of the files and folders to download, in the order the
        /// caller named them.
        remote_paths: Vec<String>,
        /// The caller's link timeout in milliseconds: its `remote-link-timeout-ms`
        /// on a connection to another machine, and `None` on this machine. After
        /// this request, both sides read past every keepalive frame on the
        /// connection, and with a value each side writes one when it has
        /// written nothing for a third of it and still waits for the other
        /// side or finishes steps of its work
        /// ([`FrameWriter::start_keepalive`](crate::transport::FrameWriter::start_keepalive)).
        /// A value below `1000` is refused with [`IpcErrorCode::RequestFailed`].
        #[serde(deserialize_with = "Option::deserialize")]
        link_timeout_ms: Option<u32>,
    },
    /// Run the request that [`Prepare`](Self::Prepare) handed the session on
    /// this connection. The answer is the held request's own answer, under
    /// this request's `request_id`. With nothing held, the session refuses it
    /// with [`IpcErrorCode::RequestFailed`] and the connection keeps serving.
    Commit,
    /// The grants whose secrets hash to `grant_token_hashes` stopped
    /// standing: the router revoked them. A terminal on another machine that
    /// one of them admitted cannot attach again with it. The answer is
    /// [`IpcResult::RemoteGrantsEnded`]. The router sends it to every session
    /// of this user's after a revoke. A caller on another machine is refused
    /// with [`IpcErrorCode::RequestFailed`].
    EndRemoteGrants {
        /// The hashes of the revoked secrets, as the token store keeps them:
        /// 64 lowercase hex characters each.
        grant_token_hashes: Vec<String>,
    },
}

/// The input fields of a client's newest painted frame, named when the client
/// attaches again ([`IpcRequestKind::Attach`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaintedInputView {
    /// The frame's
    /// [`FrameClient::typed_pane_id`](crate::frame::FrameClient::typed_pane_id).
    /// `None` when that frame showed no pane taking the input.
    pub typed_pane_id: Option<PaneId>,
    /// The frame's
    /// [`FrameClient::input_pane_moved_by_others_count`](crate::frame::FrameClient::input_pane_moved_by_others_count).
    pub input_pane_moved_by_others_count: u64,
    /// The frame's
    /// [`FrameClient::dropped_input_request_count`](crate::frame::FrameClient::dropped_input_request_count).
    pub dropped_input_request_count: u64,
}

/// The action an attached client's key fired to build a command, and the frame
/// the key was typed against.
///
/// The session names `action_reference` in the
/// [`SessionEvent::CommandRejected`](crate::event::SessionEvent::CommandRejected)
/// it sends for the command. A command whose
/// `painted_input_pane_moved_by_others_count` is below the client's count at
/// the session
/// ([`FrameClient::input_pane_moved_by_others_count`](crate::frame::FrameClient::input_pane_moved_by_others_count))
/// does not run, and is rejected with [`RejectReason::ViewChanged`].
///
/// Example: the frame with count `0` shows pane 3 focused. Another client
/// closes pane 3, and the count becomes `1`. `<leader>p x` typed against the
/// frame with count `0` closes no pane and is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiredAction {
    /// The action the key fired, such as `core:close-pane`.
    pub action_reference: ActionReference,
    /// The `input_pane_moved_by_others_count` of the newest frame the client
    /// wrote to its terminal before it read the binding's first key, `0`
    /// before its first frame. An action another caller asks the client to
    /// run carries the count of the newest frame the client wrote.
    pub painted_input_pane_moved_by_others_count: u64,
}

/// Why an attached client did not run the action an
/// [`IpcRequestKind::RunClientAction`] asked of it. The session answers the
/// caller with these two values as the rejection of its `command_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientActionRefusal {
    /// The class of the refusal, such as [`RejectReason::InvalidState`] for an
    /// action that does not apply in the client's current mode.
    pub reject_reason: RejectReason,
    /// The sentence the caller prints, such as
    /// `core:select-pane-target-left runs only in pane placement mode`.
    pub help: String,
}

/// The most `copied_bytes` one clipboard copy frame carries: 12582747. It
/// holds for [`IpcRequestKind::ClipboardCopy`] and
/// [`IpcRequestKind::ClipboardCopyPart`], and for
/// [`SessionEvent::ClipboardCopyRequested`](crate::event::SessionEvent::ClipboardCopyRequested)
/// and [`SessionEvent::ClipboardCopyPart`](crate::event::SessionEvent::ClipboardCopyPart),
/// whose frames hold fewer bytes beside the copy.
///
/// A [`Prepare`](IpcRequestKind::Prepare) carrying a `ClipboardCopy` with an
/// empty copy, the request id 18446744073709551615, 12 target bytes and
/// `has_local_clipboard_tool` false encodes to a frame of 217 bytes; true
/// encodes to 216 bytes. A pane id always encodes to 36 characters. Base64
/// writes each 3 bytes as 4 characters, so (16777216 - 217) / 4 * 3 = 12582747
/// bytes fit in one frame of
/// [`MAX_FRAME_BYTE_COUNT`](crate::transport::MAX_FRAME_BYTE_COUNT), and 3
/// bytes more do not.
pub const MAX_CLIPBOARD_COPY_PART_BYTE_COUNT: usize = 12_582_747;

/// A caller on another machine, as the router's remote listener admitted it.
/// The router writes it into the session-plane Hello of every connection it
/// opens for that caller: the attach connection, and each transfer connection
/// the caller opens with the attach's transfer ticket.
///
/// A field this build does not know is ignored. Every field below is required:
/// a misspelled name is the missing-field error for the name it displaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCaller {
    /// The identity the caller's grant was handed to, as
    /// [`sanitize_client_label`](koshi_core::client::sanitize_client_label)
    /// gives it.
    pub granted_identity: String,
    /// The hash of the grant's secret, as the token store keeps it: 64
    /// lowercase hex characters. Two connections of one grant carry the same
    /// hash, and connections of two grants carry different hashes.
    pub grant_token_hash: String,
    /// `true` when the grant reaches every session of this machine
    /// (`TokenScope::HostWide`), and `false` when it reaches one session.
    pub has_whole_machine_grant: bool,
    /// The transfer ticket the router minted when it admitted the caller's
    /// attach. The attach connection and every transfer connection opened with
    /// that ticket carry the same value. `None` on a connection a
    /// [`RemoteClientFrame::OpenTransfer`](crate::remote_wire::RemoteClientFrame::OpenTransfer)
    /// opened: that connection holds no attach and no ticket.
    #[serde(deserialize_with = "Option::deserialize")]
    pub transfer_ticket: Option<ConnectionToken>,
    /// When the grant stops working on its own, or `None` when it never
    /// does. A revoke can end the grant before it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub grant_expires_at: Option<SystemTime>,
}

impl IpcRequestKind {
    /// Whether the request carries input that an attached client's person typed
    /// or made with the mouse: `Keyboard`, `Paste`, `Mouse`,
    /// `NumberedMouse` or `SubmitCommand`.
    #[must_use]
    pub fn is_typed_input(&self) -> bool {
        matches!(
            self,
            IpcRequestKind::Keyboard { .. }
                | IpcRequestKind::Paste { .. }
                | IpcRequestKind::Mouse(_)
                | IpcRequestKind::NumberedMouse { .. }
                | IpcRequestKind::SubmitCommand { .. }
        )
    }

    /// The Hello this build opens a connection with: the versions it speaks,
    /// [`MIN_PROTOCOL_VERSION`] then [`PROTOCOL_VERSION`], the connection
    /// token the caller presents, and no `remote_caller`.
    #[must_use]
    pub fn build_hello_request(connection_token: ConnectionToken) -> IpcRequestKind {
        IpcRequestKind::Hello {
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            connection_token,
            remote_caller: None,
        }
    }

    /// The kind's name, e.g. `"SubmitCommand"`. Carries no payload: not the
    /// connection token, not the text the user typed. Safe on a log line.
    #[must_use]
    pub fn get_request_kind_name(&self) -> &'static str {
        match self {
            IpcRequestKind::Hello { .. } => "Hello",
            IpcRequestKind::Attach { .. } => "Attach",
            IpcRequestKind::Keyboard { .. } => "Keyboard",
            IpcRequestKind::Resize { .. } => "Resize",
            IpcRequestKind::CellSize { .. } => "CellSize",
            IpcRequestKind::Paste { .. } => "Paste",
            IpcRequestKind::Mouse(_) => "Mouse",
            IpcRequestKind::NumberedMouse { .. } => "NumberedMouse",
            IpcRequestKind::SubmitCommand { .. } => "SubmitCommand",
            IpcRequestKind::Discovery => "Discovery",
            IpcRequestKind::Layout { .. } => "Layout",
            IpcRequestKind::SetPanePlacementPreview { .. } => "SetPanePlacementPreview",
            IpcRequestKind::SetViewerLocalInputMode { .. } => "SetViewerLocalInputMode",
            IpcRequestKind::SetViewerConsent { .. } => "SetViewerConsent",
            IpcRequestKind::TerminalFocus { .. } => "TerminalFocus",
            IpcRequestKind::ConfirmPanePlacement { .. } => "ConfirmPanePlacement",
            IpcRequestKind::RecentEvents => "RecentEvents",
            IpcRequestKind::Restart => "Restart",
            IpcRequestKind::Leaving { .. } => "Leaving",
            IpcRequestKind::Ping => "Ping",
            IpcRequestKind::MeasureRoundTrip => "MeasureRoundTrip",
            IpcRequestKind::AcceptInputAfterRefusal { .. } => "AcceptInputAfterRefusal",
            IpcRequestKind::AttachAnswerReceived => "AttachAnswerReceived",
            IpcRequestKind::PaintedUpdate { .. } => "PaintedUpdate",
            IpcRequestKind::ClipboardCopyPart { .. } => "ClipboardCopyPart",
            IpcRequestKind::ClipboardCopy { .. } => "ClipboardCopy",
            IpcRequestKind::RunClientAction { .. } => "RunClientAction",
            IpcRequestKind::ClientActionAnswer { .. } => "ClientActionAnswer",
            IpcRequestKind::StartForward { .. } => "StartForward",
            IpcRequestKind::ForwardStartAnswer { .. } => "ForwardStartAnswer",
            IpcRequestKind::OpenOnViewer { .. } => "OpenOnViewer",
            IpcRequestKind::OpenOnViewerAnswer { .. } => "OpenOnViewerAnswer",
            IpcRequestKind::ViewerSocketAnswer { .. } => "ViewerSocketAnswer",
            IpcRequestKind::ClipboardRead { .. } => "ClipboardRead",
            IpcRequestKind::ClipboardReadAnswer { .. } => "ClipboardReadAnswer",
            IpcRequestKind::FindPaneLink { .. } => "FindPaneLink",
            IpcRequestKind::ListPaneListeningPorts { .. } => "ListPaneListeningPorts",
            IpcRequestKind::Prepare(_) => "Prepare",
            IpcRequestKind::OpenUpload { .. } => "OpenUpload",
            IpcRequestKind::OfferDownload { .. } => "OfferDownload",
            IpcRequestKind::OpenDownload { .. } => "OpenDownload",
            IpcRequestKind::DeclineDownload { .. } => "DeclineDownload",
            IpcRequestKind::RequestDownload { .. } => "RequestDownload",
            IpcRequestKind::Commit => "Commit",
            IpcRequestKind::EndRemoteGrants { .. } => "EndRemoteGrants",
        }
    }
}

/// One thing an attached client asks the session to do for a mouse event.
///
/// The wire spelling of the viewer's own `MouseAction`, variant for variant.
/// Every variant names its target. The session hit-tests nothing.
///
/// [`Command`](Self::Command) carries a command the mouse issued inside its
/// round, in its place among the other actions.
///
/// A field this build does not know is ignored. A peer that adds one still
/// decodes here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMouseAction {
    /// Move this client's scrollback view of `pane_id` by `scroll_line_count`,
    /// up into history or back down toward live output.
    Scroll {
        /// The pane whose view moves.
        pane_id: PaneId,
        /// Up into history, or down toward live output.
        is_scrolling_up: bool,
        /// Lines to move.
        scroll_line_count: usize,
    },
    /// Hand the event to the program in `pane_id` as a mouse report at the
    /// cell `pane_local_cell`. The session encodes it from that pane's live
    /// tracking level and encoding.
    Forward {
        /// The pane whose program receives the report.
        pane_id: PaneId,
        /// What the mouse did.
        mouse_kind: MouseKind,
        /// The modifier keys held during the event.
        modifier_flags: BindingModifierFlags,
        /// The cell in the pane's content the event names, `(0, 0)` at its
        /// top-left content cell.
        pane_local_cell: Point,
    },
    /// Send `arrow_count` cursor arrow keys to `pane_id` — the alternate-scroll
    /// (`?1007`) translation of a wheel tick on the alternate screen.
    AlternateScrollArrows {
        /// The pane whose program receives the arrows.
        pane_id: PaneId,
        /// Up-arrows, or down-arrows.
        is_scrolling_up: bool,
        /// How many.
        arrow_count: usize,
    },
    /// Move `pane_id`'s `border_side` border `requested_cell_count` cells, one
    /// cell per step, in the direction `resize_step` names.
    Resize {
        /// The pane whose border moves.
        pane_id: PaneId,
        /// Which of the pane's borders was grabbed.
        border_side: Direction,
        /// `1` grows the pane, `-1` shrinks it.
        resize_step: i16,
        /// How many single-cell steps the pointer travelled.
        requested_cell_count: u16,
    },
    /// Run the command through the session's command door, attributed to this
    /// client's mouse.
    Command(Box<Command>),
    /// Move this client's view of a floating pane under `command_id`, the id
    /// the client chose. A move the session refuses is answered with
    /// `CommandRejected` naming `command_id`.
    MoveFloatingPane {
        /// The id the move command carries.
        command_id: CommandId,
        /// The floating pane and its new top-left cell.
        command_args: MoveFloatingPaneArgs,
    },
}

/// One message answering an [`IpcRequest`].
///
/// The envelope's own fields are fixed: decoding rejects any field it does not
/// know. An absent `request_id` means the request could not be read. A
/// misspelled one is an error.
///
/// `Response` is the answer. A server uses `IpcResponse`, where `Response` is
/// [`IpcResult`]. A caller uses [`IncomingResponse`], where a result this
/// build does not have arrives as [`MaybeKnown::Unknown`].
pub type IpcResponse<Response = IpcResult> = Answer<Response>;

/// A response as a caller reads it: the result may name something this build
/// does not have.
pub type IncomingResponse = IpcResponse<MaybeKnown<IpcResult>>;

/// The answer to a request.
///
/// A field this build does not know is ignored. A peer that adds one still
/// decodes here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcResult {
    /// Answers [`IpcRequestKind::Hello`]: the connection is open, the ranges
    /// overlap, and the caller met the token rule for where it came from.
    Hello {
        /// The version both sides use on this connection: the highest they
        /// both speak.
        protocol_version: u32,
        /// The build version of the answering session server, e.g. `0.3.0`.
        build_version: String,
        /// The process image of the answering session server, as
        /// [`ProcessImageId::get_own`] gives it.
        process_image_id: ProcessImageId,
    },
    /// Answers [`IpcRequestKind::Attach`]: the client is registered and its
    /// event subscription is live. Every field is the server's own answer, and
    /// this frame is the last one written before the event stream starts. The
    /// client answers it with
    /// [`IpcRequestKind::AttachAnswerReceived`].
    Attached {
        /// The id the server minted for this client. A second attach mints a
        /// new one, unless its `resume_client_id` named a record the server handed back.
        client_id: ClientId,
        /// The session the client joined.
        session_id: SessionId,
        /// The session's notification queue as it stands.
        notification_queue: NotificationQueue,
        /// Every pane the session holds, in pane id order, each with whether
        /// it waits for a person.
        held_panes: Vec<HeldPane>,
        /// The fresh secret this attach minted, presented on the next attach
        /// to get this attach's view back, and with `resume_client_id` to
        /// claim this client's record after the session replaced its own
        /// process image.
        resume_token: Option<ConnectionToken>,
        /// The pane region the server holds for this client, exactly as the
        /// attach reported it.
        pane_area: Option<PaneArea>,
        /// Where the server says this client connected from, and for a client
        /// on another machine whether its grant reaches the whole machine. An
        /// answer without it fails to decode.
        client_origin: ClientOrigin,
        /// The system the session runs on, which says how a path in its panes
        /// reads. An answer without it fails to decode.
        session_os_family: OsFamily,
        /// The `request_id` of the last input the session took from the client
        /// record this attach took back: `0` when that client sent none, and
        /// `None` when the attach took back no record.
        last_taken_request_id: Option<u64>,
        /// The uptime of the session's machine when it built this answer, or
        /// `None` when its system does not give it.
        session_uptime: Option<MachineUptime>,
    },
    /// What dispatching the submitted command produced.
    CommandResult(CommandResult),
    /// The session's full description.
    Overview(SessionOverview),
    /// The session's layout: each tab's split tree and its solved rectangles.
    Layout(SessionLayout),
    /// The events the session published most recently, oldest first, each
    /// reduced to its name and the ids it named.
    RecentEvents(Vec<RecentEvent>),
    /// Answers [`IpcRequestKind::Restart`]: the reply is sent, then the
    /// session server replaces its image with the binary now on disk.
    Restarting,
    /// The request was refused.
    Error(IpcErrorPayload),
    /// Answers [`IpcRequestKind::ClipboardCopyPart`]: the session holds the
    /// part, and the caller sends the next part.
    ClipboardCopyPartTaken,
    /// Answers [`IpcRequestKind::ClipboardCopy`], and an
    /// [`IpcRequestKind::ClipboardCopyPart`] the session does not take: the
    /// copy is over, and the session holds none of its bytes.
    ClipboardCopyRouted {
        /// `true` when the copy waits for the recipient's connection, whether
        /// the recipient is on another machine or on this machine without a
        /// real clipboard tool. `false` when the recipient is on this machine and
        /// the stand-in runs a real clipboard tool with the copy.
        is_copy_taken_by_terminal: bool,
    },
    /// Answers [`IpcRequestKind::ClipboardCopy`] and an
    /// [`IpcRequestKind::ClipboardCopyPart`] the session does not take: no
    /// copy was routed, and the session holds none of its bytes.
    ClipboardCopyRefused {
        /// Why the copy was not routed.
        refusal: ClipboardCopyRefusal,
    },
    /// Answers [`IpcRequestKind::Prepare`]: the session holds the request, and
    /// runs it when [`IpcRequestKind::Commit`] arrives.
    Prepared,
    /// Answers [`IpcRequestKind::OpenUpload`]: the upload is open on this
    /// connection.
    UploadOpened {
        /// The bytes the staging folder already holds for each entry, in entry
        /// order: `0` for a fresh upload and for each folder. The caller sends
        /// each file from its held count.
        held_byte_count_by_entry: Vec<u64>,
    },
    /// Answers [`IpcRequestKind::OpenUpload`]: the upload is refused, and
    /// nothing was written for it. The session then closes the connection.
    UploadRefused {
        /// Why it was refused.
        upload_refusal: UploadRefusal,
    },
    /// Answers [`IpcRequestKind::OpenUpload`]: the upload finished on an
    /// earlier connection, and no byte is sent again. The session then
    /// closes the connection.
    UploadAlreadyFinished {
        /// The final path of each top-level entry, in entry order, as the
        /// `UploadFinished` frame of that connection named them.
        remote_paths: Vec<String>,
    },
    /// Answers [`IpcRequestKind::OfferDownload`]: the offer waits on the queue
    /// of the terminal `receiving_client_label` names.
    DownloadOffered {
        /// The label of the receiving terminal: `alice (laptop)`.
        receiving_client_label: String,
        /// The sum of the byte counts of every file the offer holds.
        total_byte_count: u64,
    },
    /// Answers [`IpcRequestKind::OfferDownload`]: the receiving terminal runs
    /// as the account that runs the session, on this machine, and reads the
    /// files where they are. Nothing was offered.
    DownloadAlreadyHere,
    /// Answers [`IpcRequestKind::OpenDownload`]: the download is open on this
    /// connection.
    DownloadOpened {
        /// The files and folders, parents before their children.
        transfer_entries: Vec<TransferEntry>,
        /// The bytes the caller holds of each entry, as the session accepts
        /// them, in entry order. The session sends each file from its count.
        held_byte_count_by_entry: Vec<u64>,
    },
    /// Answers [`IpcRequestKind::RequestDownload`]: the session walked the
    /// paths, and waits for what the caller holds of each file.
    DownloadListed {
        /// The files and folders, parents before their children.
        transfer_entries: Vec<TransferEntry>,
        /// The system the session runs on, which says how each requested path
        /// names its last file or folder. An answer without it fails to decode.
        session_os_family: OsFamily,
    },
    /// Answers [`IpcRequestKind::OfferDownload`],
    /// [`IpcRequestKind::OpenDownload`] and
    /// [`IpcRequestKind::RequestDownload`]: the request is refused, and
    /// nothing was sent for it. After an `OfferDownload` the connection keeps
    /// serving, and after the other two the session closes it.
    DownloadRefused {
        /// Why it was refused.
        download_refusal: DownloadRefusal,
    },
    /// Answers [`IpcRequestKind::EndRemoteGrants`]: the session applied it.
    RemoteGrantsEnded,
    /// Answers [`IpcRequestKind::StartForward`]: the receiving terminal
    /// started the forward.
    ForwardStarted {
        /// The record's id at the router.
        forward_id: u64,
        /// The listen end with its bound port filled in.
        bound_listen_end: crate::forward_stream::ForwardListenEnd,
        /// The label of the receiving terminal: `alice (laptop)`.
        receiving_client_label: String,
    },
    /// Answers [`IpcRequestKind::StartForward`] and
    /// [`IpcRequestKind::ListPaneListeningPorts`]: the request was
    /// refused, with the reason as a sentence.
    ForwardRefused {
        /// Why it was refused.
        message: String,
    },
    /// Answers [`IpcRequestKind::ListPaneListeningPorts`]: the ports
    /// the pane's processes listen on, in port order.
    PaneListeningPorts {
        /// The listening ports.
        ports: Vec<u16>,
    },
    /// Answers [`IpcRequestKind::OpenOnViewer`]: the receiving terminal
    /// settled every target or refused the first failing one.
    ViewerOpenResult(ViewerOpenOutcome),
    /// Answers [`IpcRequestKind::ClipboardRead`]: the clipboard text, empty
    /// text included, or the typed refusal.
    ClipboardRead(ClipboardReadOutcome),
}

/// One viewer target an `OpenOnViewer` request opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewerOpenTarget {
    /// A URL in any scheme.
    Url {
        /// The URL text.
        url: String,
    },
    /// A file named by root-relative path components on the session machine.
    File {
        /// The path components, root excluded.
        #[serde(deserialize_with = "deserialize_session_path_names")]
        path_names: Vec<String>,
    },
    /// A folder named by root-relative path components on the session machine.
    Folder {
        /// The path components, root excluded.
        #[serde(deserialize_with = "deserialize_session_path_names")]
        path_names: Vec<String>,
    },
}

/// How the viewer opens each target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerOpenOptions {
    /// The application to open the targets with, when the caller named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_name: Option<String>,
    /// Whether the viewer reveals the target in its file manager.
    #[serde(default)]
    pub is_revealed: bool,
    /// Whether the viewer opens a new application instance.
    #[serde(default)]
    pub is_new_instance: bool,
    /// Whether the viewer opens the target without bringing it forward.
    #[serde(default)]
    pub is_in_background: bool,
}

/// Read the ordered targets. An open request names at least one target.
pub(crate) fn deserialize_viewer_open_targets<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ViewerOpenTarget>, D::Error> {
    let targets = Vec::<ViewerOpenTarget>::deserialize(deserializer)?;
    if targets.is_empty() {
        return Err(de::Error::custom(
            "an open request needs at least one target",
        ));
    }
    Ok(targets)
}

/// Check the name rules common to all session machines. Drive rules depend
/// on the session machine, not on the viewer that reads the message.
fn deserialize_session_path_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let path_names = Vec::<String>::deserialize(deserializer)?;
    crate::file_service::validate_path_names(&path_names, false)
        .map_err(|_| de::Error::custom("invalid session path component"))?;
    Ok(path_names)
}

/// The outcome of one ordered list of viewer targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewerOpenOutcome {
    /// Every target opened.
    Opened,
    /// The first target that failed, and why.
    Refused {
        /// The first failing target.
        failed_target: ViewerOpenTarget,
        /// Why it failed.
        refusal: ViewerOpenRefusal,
    },
}

/// Why a receiving terminal refused an `OpenOnViewer` target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewerOpenRefusal {
    /// No attached terminal can handle the request.
    NoReceivingTerminal,
    /// More than one attached terminal can handle it and no client was named.
    AmbiguousReceivingTerminal {
        /// The candidate client ids.
        candidate_client_ids: Vec<ClientId>,
    },
    /// The session handled the target without sending it to a viewer.
    HandledLocally,
    /// The receiving terminal disconnected before it answered.
    ReceivingTerminalDisconnected,
    /// The viewer user denied the request.
    Denied,
    /// No viewer application can open the target.
    MissingOpener,
    /// A viewer application exists but could not open the target.
    OpenFailed,
    /// The target kind is not supported by the viewer.
    WrongTargetKind,
    /// This terminal cannot apply one requested open option.
    UnsupportedOption {
        /// The option the terminal cannot apply.
        option_name: String,
    },
    /// The session folder needed to resolve the path is unavailable.
    SessionFolderUnavailable,
    /// The forward needed to reach the viewer is unavailable.
    ForwardUnavailable,
    /// The path names failed validation on the session OS.
    InvalidPathNames,
    /// The URL text names no scheme ([`find_url_scheme`]), or names the
    /// `file` scheme.
    InvalidUrl,
    /// The person at the receiving terminal answered the open question with
    /// `Deny`.
    DeclinedByViewer,
    /// The receiving terminal holds the most questions it keeps, and could not
    /// ask one more.
    QuestionLimitReached,
    /// The question about the request is longer than one notification of the
    /// receiving terminal holds, 4096 bytes, so the terminal did not ask it.
    QuestionTooLong,
}

/// The scheme of `url_text`: the text before its first `:`, when that text
/// is a URL scheme ([`koshi_core::text::is_url_scheme`]). `None` for every
/// other text, so a Windows path names none.
///
/// Example: `zoommtg://join?id=1` gives `zoommtg`, and `C:\\folder`,
/// `report.pdf` and `1http://host` give `None`.
#[must_use]
pub fn find_url_scheme(url_text: &str) -> Option<&str> {
    let (scheme, _rest) = url_text.split_once(':')?;
    koshi_core::text::is_url_scheme(scheme).then_some(scheme)
}

/// The result of one `ClipboardRead` or the viewer's answer to one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardReadOutcome {
    /// The viewer read the clipboard. Empty text is valid.
    Text {
        /// The clipboard text.
        clipboard_text: String,
    },
    /// The viewer did not read the clipboard.
    Refused {
        /// Why it did not.
        refusal: ClipboardReadRefusal,
    },
}

impl fmt::Debug for ClipboardReadOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { .. } => write!(formatter, "Text({REDACTED})"),
            Self::Refused { refusal } => formatter.debug_tuple("Refused").field(refusal).finish(),
        }
    }
}

/// Why a `ClipboardRead` returned no text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardReadRefusal {
    /// No attached terminal can read the clipboard.
    NoReceivingTerminal,
    /// The receiving terminal disconnected before it answered.
    ReceivingTerminalDisconnected,
    /// The caller lacks access to the receiving terminal's clipboard.
    MissingAccess,
    /// The pane holds a secret, so its clipboard is not read.
    SecretPane,
    /// The viewer user denied the read.
    Denied,
    /// The viewer did not answer in time.
    TimedOut,
    /// The viewer could not read its clipboard.
    ReadFailed,
    /// The requested OSC 52 selection is not the clipboard.
    UnsupportedSelection,
    /// The receiving terminal is already answering another clipboard read.
    ReadingInProgress,
    /// The clipboard text reply is longer than one IPC frame.
    ReplyTooLarge {
        /// The most bytes one IPC reply frame may carry.
        maximum_reply_byte_count: usize,
    },
    /// The receiving terminal holds the most questions it keeps, and could not
    /// ask one more.
    QuestionLimitReached,
}

/// Why a stand-in clipboard tool copy did not reach a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardCopyRefusal {
    /// `pane-clipboard-writes` does not allow writes.
    PaneClipboardWritesDisabled,
    /// The copy is longer than `max-copy-bytes`.
    CopyTooLarge {
        /// The most decoded bytes one copy may carry.
        maximum_copy_byte_count: usize,
    },
    /// The session holds no such pane.
    PaneNotFound,
    /// The client that last operated the pane is no longer in its session.
    OperatorLeft {
        /// The label the operator had: `bob (laptop)`.
        client_label: String,
    },
    /// No attached terminal can take the copy for the pane.
    NoReceivingTerminal,
    /// More than one terminal is attached to the pane's session and no
    /// operator is recorded.
    SeveralReceivingTerminals,
    /// The receiving terminal takes no copy that a program of this server
    /// makes: its `allow-clipboard-writes` is off.
    ViewerClipboardWritesDisabled {
        /// The label of the receiving terminal: `bob (laptop)`.
        client_label: String,
    },
    /// The receiving terminal did not take the copy.
    ReceivingTerminalRefused {
        /// The label of the receiving terminal: `bob (laptop)`.
        client_label: String,
    },
}

/// What a [`IpcRequestKind::FindPaneLink`] found at the requested cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneLink {
    /// The cell names no link, the pane or the line is gone, or the client may
    /// not act on the session machine's files.
    NoLink,
    /// The cell names a URI that is no file of the session machine.
    Uri {
        /// The link URI.
        uri: String,
    },
    /// The cell's text reads as a path of the session machine, and it names no
    /// file and no folder there.
    MissingPath {
        /// The path, without its quotes, its line and its column.
        path_text: String,
    },
    /// The cell names a file or a folder that exists on the session machine.
    SessionPath {
        /// The path components, root excluded. On a Windows session machine the
        /// first one is the drive letter.
        #[serde(deserialize_with = "deserialize_session_path_names")]
        path_names: Vec<String>,
        /// The `file://` URI of the path, with the session machine's name as
        /// its host.
        file_uri: String,
        /// What the path leads to.
        path_kind: SessionPathKind,
        /// The optional source location in the file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<PaneLinkLocation>,
        /// What names the file in the pane: the path or the URL as the program
        /// printed it, or the URI of the cell's OSC 8 link. A printed path holds
        /// no quotes, no line and no column.
        link_text: String,
    },
}

/// What the path of a [`PaneLink::SessionPath`] leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionPathKind {
    /// A regular file.
    File,
    /// A folder.
    Folder,
}

/// A nonzero source line and optional nonzero column in a linked file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLinkLocation {
    /// The one-based line number; zero is refused.
    pub line_number: NonZeroU32,
    /// The one-based column number; zero is refused, and a column requires a
    /// line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_number: Option<NonZeroU32>,
}

/// What a receiving terminal settled on for one `StartForward`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardStartOutcome {
    /// The terminal started the forward.
    Started {
        /// The record's id at the router.
        forward_id: u64,
        /// The listen end with its bound port filled in.
        bound_listen_end: crate::forward_stream::ForwardListenEnd,
    },
    /// The terminal did not start the forward.
    Refused {
        /// Why it did not, in the words for a reader on the session's machine:
        /// this terminal's machine is `that machine`.
        message: String,
    },
}

/// The refusal a `ListPaneListeningPorts` carries when the session
/// holds no such pane. A caller that asks several sessions reads this
/// exact sentence as "keep looking".
#[must_use]
pub fn format_no_such_pane_message(pane_id: PaneId) -> String {
    format!("no pane {pane_id} in this session")
}

/// Why a request was refused.
///
/// A field this build does not know is ignored, and so is a
/// [`code`](Self::code) it has no name for. Every refusal carries a
/// [`message`](Self::message) a person can read.
///
/// Example — a build with no `RateLimited` code reads
/// `{"code":"RateLimited","message":"too many attach requests"}` as
/// [`IpcErrorCode::Unknown`] and still shows the sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcErrorPayload {
    /// The refusal, as a value a caller can branch on. A code this build has
    /// no name for reads as [`IpcErrorCode::Unknown`].
    #[serde(default, deserialize_with = "crate::wire::deserialize_or_default")]
    pub code: IpcErrorCode,
    /// A human-facing sentence naming what was wrong.
    pub message: String,
}

/// The kinds of refusal a request can meet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcErrorCode {
    /// The token presented does not match the session's.
    BadToken,
    /// The caller and this build share no protocol version. The message names
    /// both ranges.
    UnsupportedVersion,
    /// The caller named a request kind this build does not have. The message
    /// names it. The connection stays open.
    UnsupportedKind,
    /// The bytes received are not a request this build can read.
    MalformedRequest,
    /// The request was read, and this peer could not carry it out. The message
    /// names what stopped it, such as `the binary at /opt/koshi could not be
    /// read: No such file or directory`.
    RequestFailed,
    /// The caller named a target this build does not have. The message names
    /// it.
    NotFound,
    /// The requested read-only snapshot exceeds a bounded resource limit.
    ResourceLimit,
    /// A request arrived before [`IpcRequestKind::Hello`] opened the
    /// connection.
    HelloRequired,
    /// The caller is another user of this machine, and this Koshi serves only
    /// the user who started it. The message names the `koshi.kdl` setting that
    /// lets other users in.
    OtherUsersOff,
    /// The session is replacing its process image and runs no request in
    /// this image. The request did not run. The same request, sent once the
    /// session advertises the endpoint of its new image, runs there.
    Restarting,
    /// A refusal this build has no name for, from a newer koshi. The
    /// [`message`](IpcErrorPayload::message) beside it still reads.
    #[default]
    Unknown,
}

/// The session protocol, as a serve loop sees it: what a session server
/// answers on its own session's control socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPlane;

impl crate::plane::Plane for SessionPlane {
    type RequestKind = IpcRequestKind;
    type Response = IpcResult;
    type Gate = crate::handshake::Handshake;

    fn build_refusal_response(error_payload: IpcErrorPayload) -> IpcResult {
        IpcResult::Error(error_payload)
    }

    fn build_hello_response(agreed_protocol_version: u32, build_version: &str) -> IpcResult {
        IpcResult::Hello {
            protocol_version: agreed_protocol_version,
            build_version: build_version.to_string(),
            process_image_id: ProcessImageId::get_own(),
        }
    }
}

impl WireVariants for IpcRequestKind {
    /// Every request kind this build has: one entry per variant of
    /// [`IpcRequestKind`], spelled as [`IpcRequestKind::get_request_kind_name`] spells it.
    const VARIANTS: &'static [&'static str] = &[
        "Hello",
        "Attach",
        "Keyboard",
        "Resize",
        "CellSize",
        "Paste",
        "Mouse",
        "NumberedMouse",
        "SubmitCommand",
        "Discovery",
        "Layout",
        "SetPanePlacementPreview",
        "SetViewerLocalInputMode",
        "SetViewerConsent",
        "TerminalFocus",
        "ConfirmPanePlacement",
        "RecentEvents",
        "Restart",
        "Leaving",
        "Ping",
        "MeasureRoundTrip",
        "AcceptInputAfterRefusal",
        "AttachAnswerReceived",
        "PaintedUpdate",
        "ClipboardCopyPart",
        "ClipboardCopy",
        "RunClientAction",
        "ClientActionAnswer",
        "StartForward",
        "ForwardStartAnswer",
        "OpenOnViewer",
        "OpenOnViewerAnswer",
        "ViewerSocketAnswer",
        "ClipboardRead",
        "ClipboardReadAnswer",
        "FindPaneLink",
        "ListPaneListeningPorts",
        "Prepare",
        "OpenUpload",
        "OfferDownload",
        "OpenDownload",
        "DeclineDownload",
        "RequestDownload",
        "Commit",
        "EndRemoteGrants",
    ];
}

impl WireName for IpcRequestKind {
    fn get_wire_name(&self) -> &'static str {
        self.get_request_kind_name()
    }
}

impl WireVariants for IpcResult {
    /// Every answer this build has: one entry per variant of [`IpcResult`],
    /// spelled as [`WireName::get_wire_name`] spells it.
    const VARIANTS: &'static [&'static str] = &[
        "Hello",
        "Attached",
        "CommandResult",
        "Overview",
        "Layout",
        "RecentEvents",
        "Restarting",
        "Error",
        "ClipboardCopyPartTaken",
        "ClipboardCopyRouted",
        "ClipboardCopyRefused",
        "Prepared",
        "UploadOpened",
        "UploadRefused",
        "UploadAlreadyFinished",
        "DownloadOffered",
        "DownloadAlreadyHere",
        "DownloadOpened",
        "DownloadListed",
        "DownloadRefused",
        "RemoteGrantsEnded",
        "ForwardStarted",
        "ForwardRefused",
        "PaneListeningPorts",
        "ViewerOpenResult",
        "ClipboardRead",
    ];
}

impl WireName for IpcResult {
    fn get_wire_name(&self) -> &'static str {
        match self {
            IpcResult::Hello { .. } => "Hello",
            IpcResult::Attached { .. } => "Attached",
            IpcResult::CommandResult(_) => "CommandResult",
            IpcResult::Overview(_) => "Overview",
            IpcResult::Layout(_) => "Layout",
            IpcResult::RecentEvents(_) => "RecentEvents",
            IpcResult::Restarting => "Restarting",
            IpcResult::Error(_) => "Error",
            IpcResult::ClipboardCopyPartTaken => "ClipboardCopyPartTaken",
            IpcResult::ClipboardCopyRouted { .. } => "ClipboardCopyRouted",
            IpcResult::ClipboardCopyRefused { .. } => "ClipboardCopyRefused",
            IpcResult::Prepared => "Prepared",
            IpcResult::UploadOpened { .. } => "UploadOpened",
            IpcResult::UploadRefused { .. } => "UploadRefused",
            IpcResult::UploadAlreadyFinished { .. } => "UploadAlreadyFinished",
            IpcResult::DownloadOffered { .. } => "DownloadOffered",
            IpcResult::DownloadAlreadyHere => "DownloadAlreadyHere",
            IpcResult::DownloadOpened { .. } => "DownloadOpened",
            IpcResult::DownloadListed { .. } => "DownloadListed",
            IpcResult::DownloadRefused { .. } => "DownloadRefused",
            IpcResult::RemoteGrantsEnded => "RemoteGrantsEnded",
            IpcResult::ForwardStarted { .. } => "ForwardStarted",
            IpcResult::ForwardRefused { .. } => "ForwardRefused",
            IpcResult::PaneListeningPorts { .. } => "PaneListeningPorts",
            IpcResult::ViewerOpenResult(_) => "ViewerOpenResult",
            IpcResult::ClipboardRead(_) => "ClipboardRead",
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
