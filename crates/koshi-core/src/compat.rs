//! Every versioned surface koshi carries, in one table.
//!
//! A surface is anything two koshi builds must agree on to work together: a
//! wire protocol they speak, or a file one writes and another reads. Each
//! surface carries its own version number.
//!
//! # The cadence rule
//!
//! `maximum_version` moves in the same commit as the change that requires it.
//! Three changes require it:
//!
//! - An existing field changes its type.
//! - An existing field changes its meaning.
//! - A field is added that one side must not send until it knows the other
//!   reads it.
//!
//! Adding or removing a field that both sides still decode leaves
//! `maximum_version` where it is.
//!
//! The first such change after a release sets `maximum_version` to
//! `released_version + 1`. `maximum_version` then holds until the next
//! release, however many further changes land: one release cycle moves a
//! surface one step at most.
//!
//! [`Surface::find_version_problem`] checks this rule, and a test runs the whole
//! table through it.
//!
//! The release commit sets each `released_version` to its `maximum_version`.
//! On a `vX.Y.Z` tag, `release.yml` runs the ignored test
//! `every_surface_records_this_release_as_released`, which fails on a surface
//! whose `released_version` is not its `maximum_version`. A pre-release tag,
//! such as `v0.7.0-pr.1`, skips that test.

/// One versioned surface: what two builds must agree on, and the versions this
/// build speaks of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    /// What this surface is called in plain words, e.g. `"session protocol"`.
    /// Used in the message a failing check prints.
    pub surface_name: &'static str,
    /// The lowest version this build accepts. A peer whose highest is below it
    /// is refused.
    pub minimum_version: u32,
    /// The highest version this build speaks, and the one it uses when the peer
    /// speaks it too.
    pub maximum_version: u32,
    /// The version the last released koshi spoke of this surface, or `None`
    /// when no release has carried it.
    ///
    /// With `None`, [`Surface::find_version_problem`] checks only that
    /// `minimum_version` does not exceed `maximum_version`; `maximum_version`
    /// may hold any value.
    pub released_version: Option<u32>,
}

/// The session protocol: what an attached client and a session server speak
/// over that session's control socket.
///
/// `v0.1.0` spoke 1, `v0.2.0` and `v0.3.0` spoke 2, `v0.4.0` spoke 3, `v0.5.0`
/// spoke 4, `v0.6.0` spoke 5, and `v0.7.0` speaks 6. This build speaks 7. The
/// floor is 7: a peer that speaks 6 is refused at the handshake.
///
/// The following shapes differ between 6 and 7. This build writes version 7 on
/// every session connection:
///
/// - The `Attach` request carries `viewer_consent`: what the caller lets
///   this server do on the caller's machine. An `Attach` without the field
///   fails to decode. 6 has no such field.
/// - The `Attached` answer carries `client_origin`: where the session says
///   the client connected from, and for a client on another machine whether
///   its grant reaches the whole machine. An `Attached` without the field
///   fails to decode. 6 has no such field.
/// - The `Attached` answer carries `session_os_family`: whether the session
///   runs on Windows or on a POSIX system. An `Attached` without the field
///   fails to decode. 6 has no such field.
/// - The `DownloadListed` answer carries `session_os_family`, and the caller
///   checks each top-level name it lists by the path rule of that system. A
///   `DownloadListed` without the field fails to decode. 6 has no such field.
/// - The `SetViewerConsent` request says what the attached client lets the
///   session do on its machine, changed after the attach. 6 has no such
///   request.
/// - The `StartForward` request starts a forward through the attached
///   terminal that receives it, `ForwardStartAnswer` carries that
///   terminal's answer, and `ListPaneListeningPorts` lists the ports a
///   pane's programs listen on. 6 has no such requests.
/// - The `PaneListeningPortsChanged` event carries the session's set of
///   pane listening ports to each client that may receive automatic
///   forwards. 6 has no such event.
/// - The `ViewerSocketAnswer` request answers a `ViewerSocketRequested`
///   event, and the viewer socket binary frame kind carries agent bytes
///   and stream ends. 6 has no such request or frame kind.
/// - The `ClipboardCopyRequested` and `ClipboardCopyPart` events carry a
///   copy for the client's clipboard as its pane, targets and bytes. 6
///   carries it as the `OSC 52` sequence in `HostWrite` and
///   `HostWritePart`, and 7 has no `HostWritePart`.
/// - The `MeasureRoundTrip` request asks for one `RoundTripAnswer` event,
///   which carries `session_uptime`, the uptime of the session's machine. 6 has
///   no such request or event.
/// - A request carries `typed_at`: when the person typed the input it holds, on
///   the uptime clock of the session's machine. The session refuses an input
///   with no `typed_at`, and one older than 30 seconds. 6 has no such field.
/// - The `Attached` answer carries `last_taken_request_id`, the last input the
///   session took from the client that comes back, and `session_uptime`. 6 has no
///   such fields.
/// - The client of each frame carries `last_taken_request_id` and
///   `input_refusal_count`, and the `AcceptInputAfterRefusal` request answers a
///   refusal. A frame of 6 has no such fields, and 6 has no such request.
/// - Each tab of a frame and of a placement preview carries
///   `last_pane_placement`: the command id and the source panes of the last
///   pane placement that named the tab. 6 has no such field.
/// - 7 has no `PanePlacementCommitted` event.
/// - The `Discovery` answer carries `started_by` in its session and
///   `session_start`: the grant that started the session from another
///   machine, and the record of that start. 6 has no such fields.
/// - The `Attach` and `Resize` requests carry `can_pan_panes`: whether the
///   client can move its view over a pane larger than its content rect. A
///   request without the field fails to decode. 6 has no such field.
/// - A pane of a frame, a minimized floating pane of a frame and a pane of the
///   `Discovery` answer carry `pane_name` and `pane_folder`. 6 carries one
///   `pane_title`.
/// - The `TogglePaneFullscreen` command names a pane, or none for the focused
///   one. 6 names none and has no arguments.
/// - Each tab entry of a frame carries `pane_name` and `pane_folder`, those of
///   the pane the client has focused in that tab. 6 has no such fields.
///
/// A restart request the session reads and refuses is answered with the
/// `RequestFailed` code and a sentence naming what stopped the restart. A
/// `v0.5.0-pr.1` session, which also speaks 4, and a `v0.4.0` session answer
/// it with the `MalformedRequest` code and the same kind of sentence.
pub const SESSION_PROTOCOL: Surface = Surface {
    surface_name: "session protocol",
    minimum_version: 7,
    maximum_version: 7,
    released_version: Some(6),
};

/// The control plane: what a caller and the router speak over the router's
/// socket.
///
/// `v0.4.0` speaks 2. `v0.5.0`, `v0.6.0` and `v0.7.0` speak 3. This build
/// speaks 4. The floor is 3.
///
/// Version 4 adds the `ListForwards` and `CloseForward` requests and
/// their `ForwardsListed` and `ForwardsClosed` answers. A router
/// speaking 3 answers them with the `UnsupportedKind` refusal. The
/// caller adds the koshi that router runs to its sentence.
///
/// Version 4 has the `OpenConfiguredRemotePort` request in place of
/// `EnableRemote`, and the `RemotePortOpen`, `RemotePortQuestion` and
/// `RemotePortRefused` answers in place of `RemoteEnabled`. A router speaking 3
/// answers `OpenConfiguredRemotePort` with the `UnsupportedKind` refusal.
/// A router speaking 4 answers the `EnableRemote` of a caller that speaks 3 with
/// the `RequestFailed` code, and its sentence names the koshi that router runs.
///
/// Version 4 adds the `CreateInvite` and `CancelInvites` requests and their
/// `InviteCreated` and `InvitesCancelled` answers, and the
/// `FindTailscaleDevice` request and its `TailscaleDeviceFound` answer.
///
/// Version 4 adds `environment` to `CreateSession`: the variables the new
/// session starts with. A router speaking 3 ignores it, and a request without
/// it starts the session with the environment of the router.
///
/// Version 4 adds `is_claim_required` to `CreateSession`, and the
/// `ClaimSession` request with its `SessionClaimed` answer. With
/// `is_claim_required` `Some(true)`, the router ends the new session when the
/// connection closes before a `ClaimSession` for it. The Hello of a connection
/// that sends such a create asks for version 4 at least, so a router speaking
/// 3 refuses that Hello and answers the create with `HelloRequired`.
///
/// Version 4 adds the session folder requests: `OpenSessionFolder`,
/// `CloseSessionFolder`, `FollowSessionFolder`, `AnswerWaitingEdit` and
/// `SendWaitingEdits`, with their `SessionFolderOpened`, `SessionFolderClosed`, `SessionFolderChanged`,
/// `WaitingEditsPart` and `WaitingEditAnswered` answers. A
/// `FollowSessionFolder` gets one `SessionFolderChanged` at once and one per
/// change. A change with more waiting edits than one answer takes has
/// `WaitingEditsPart` answers before it. `SendWaitingEdits` is answered with
/// `WaitingEditAnswered`. `SessionFolderOpened` carries the count of the edits
/// that wait in the folder.
///
/// The `Hello` answer carries `process_image_id`: the id of the answering
/// router's process image, which a restart into a new image changes. A
/// `v0.5.0` router leaves it out, and a `v0.5.0` caller ignores it.
///
/// The `RemoteStatus` answer carries `remote_listen_address`: the address of
/// the open remote listener, and with none open the one the port opens on. A
/// router speaking 3 always names the one it read, which is where
/// its listener is. The answer also carries `config_file_path`: the `koshi.kdl`
/// the answering router read when it started. A `v0.5.0` router leaves it out,
/// which reads as `None`, and a `v0.5.0` caller ignores it. `closed_reason`
/// says why the port is closed, and `address_watch_error` why the port does not
/// follow its address. `waiting_edit_counts` counts the edits that wait in each
/// session folder of a router speaking 4. A router that leaves them out reads as
/// `None`.
///
/// A request the router reads and refuses, other than one naming a session it
/// does not have, is answered with the `RequestFailed` code. A `v0.5.0-pr.1`
/// router, which also speaks 3, and a `v0.4.0` router answer it with the
/// `MalformedRequest` code.
pub const CONTROL_PROTOCOL: Surface = Surface {
    surface_name: "control plane",
    minimum_version: 3,
    maximum_version: 4,
    released_version: Some(3),
};

/// The supervisor link: what a session server and the process holding its panes
/// speak.
///
/// `v0.4.0` speaks 1, `v0.5.0` speaks 2, and `v0.6.0` and `v0.7.0` speak 3. The
/// floor is 2.
///
/// Version 3 gives each pane an output window: the supervisor sends at most
/// that many bytes of one pane's output ahead of the session's
/// `GrantPaneOutput` requests. Each pane's output travels as a binary frame.
pub const SUPERVISOR_PROTOCOL: Surface = Surface {
    surface_name: "supervisor link",
    minimum_version: 2,
    maximum_version: 3,
    released_version: Some(3),
};

/// The remote access token store: the file this machine keeps its grants and
/// its invites in.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. This build writes 3.
/// Formats 1 and 2 are converted before the token store is opened.
///
/// Format 3 adds `invite_records`, the invites `koshi invite` made. An invite
/// for a Tailscale device holds `tailscale_node_id`. A store of format 1 or 2
/// becomes one with no invite.
pub const TOKEN_STORE_FORMAT: Surface = Surface {
    surface_name: "token store format",
    minimum_version: 1,
    maximum_version: 3,
    released_version: Some(2),
};

/// The remote protocol: what a client on another machine and this machine's
/// TLS listener speak before any session is reached.
///
/// `v0.4.0` speaks 1. `v0.5.0` and `v0.6.0` speak 2. `v0.7.0` speaks 3.
/// This build speaks 4. The floor is 4: a peer that speaks 3 is refused
/// with the sentence naming both version ranges. Its two ends are different
/// machines. The session protocol the two ends settle after the Welcome is a
/// separate surface, [`SESSION_PROTOCOL`].
///
/// In 4, `Welcome` carries `access_term`: how long the grant that admitted the
/// connection still works and how long it works in all, or no value for a grant
/// with no end.
///
/// In 4, a `Request` starts a session with `StartSession`, answered with
/// `SessionStarted` or `SessionNotStarted`, and each session row carries
/// `started_by`: the name of the grant that started the session from another
/// machine, for a grant that reaches the whole machine.
///
/// The following frames are in 4 and not in 3:
///
/// - `ForwardHello` opens a forward connection: it names the remote
///   protocol versions, a forward credential, and, on a return dial, the
///   resume token of the last `ForwardAdmitted` with the client's stream
///   resume: the written and received byte counts of each stream the
///   client still holds, whether that stream stands open, and the highest
///   router stream id the client has seen.
/// - `ForwardAdmitted` answers a `ForwardHello`: it carries the settled
///   remote protocol version, a new resume token, and, when the router took
///   a returning connection back, the router's stream resume in the same
///   shape, with the highest viewer stream id it has seen.
/// - `FileServiceHello` opens a file service connection: it names the
///   remote protocol versions and the secret of a whole-machine grant.
/// - `FileServiceAdmitted` answers a `FileServiceHello`: it carries the
///   settled remote protocol version. The stream frames of a file service
///   connection follow it.
/// - A call stream open of a file service connection carries the call and its
///   urgency: foreground or background. The stream's bytes from the viewer are
///   the range bytes of a write call. The router sends the bytes of a
///   background call stream only while no foreground stream has bytes to send.
///   `RaiseStreamUrgency` makes a background call stream that the viewer
///   opened foreground. `CreateFile`, `CreateFolder` and `CreateLink` carry
///   a create request id, and `FindCreatedFile` gives the entry that a create
///   with that id made.
/// - A `Refused` frame can carry the sentence of a grant that holds as many
///   live connections as it may.
/// - `RedeemInvite` opens a connection that uses an invite: it names the
///   remote protocol versions, the one-time secret of the invite code, the
///   name of the device, the hash of the secret the device keeps, and the
///   hash of the secret it held before, when it held one.
/// - `InviteRedeemed` and `InviteRefused` answer a `RedeemInvite`: the
///   grant stands, or the reason it does not. The connection then closes.
/// - `CollectInvite` opens a connection that asks for the invite of the
///   Tailscale device it comes from: it names the remote protocol versions and
///   the hash of the secret the device holds, when it holds one.
/// - `InviteCollected` and `CollectRefused` answer a `CollectInvite`: an
///   invite code, or the reason there is none. The connection then closes.
/// - A stream open the other side has not answered stays across a dropped
///   link. A return opens it when the other side lists it as open, and
///   sends its open again when its id is above the highest id the other
///   side has seen.
/// - The frames a forward connection carries after its `ForwardAdmitted`:
///   stream open, opened, and refusal frames, window grants, end-of-input
///   and reset frames, data frames, `LinkProbe` and its `LinkProbeAnswer`,
///   and the viewer's `Goodbye`.
/// - The forward record frames a forward connection carries after its
///   `ForwardAdmitted`: register, list and close asks and their answers,
///   and the record-ended notice. A register ask of a grant past its end
///   time is refused with `AccessEnded`. A stream open carries the id of the
///   forward record it belongs to, and each side opens streams: the
///   viewer odd identifiers, the router even ones.
///
/// The following frames are in 3 and not in 2:
///
/// - `Bridged` comes once before the session's own frames, and carries the
///   transfer ticket of an admitted `Attach`, or no ticket after an admitted
///   `OpenTransfer`.
/// - `TransferHello` opens a transfer connection with that ticket, in place of
///   a `Hello`.
/// - `OpenTransfer` opens a transfer connection to one session with no attach.
/// - `TransferWaiting` tells a transfer connection that it waits for a free
///   place among its grant's transfer connections. A client that closes the
///   connection, or sends a byte, while it waits is dropped.
///
/// An `Attach` may carry `link_timeout_ms`, and a value below `1000` is
/// refused. A listener that does not know the field ignores it, and an
/// `Attach` without it sets no time limit on the bridge.
///
/// The `Refused` that answers a Hello whose secret the listener does not
/// admit carries `remote_protocol_version`, the version settled from that
/// Hello. A `v0.5.0` dialer ignores the field, and a `v0.5.0` listener leaves
/// it out, which reads as `None`.
///
/// The `Refused` that answers a Hello whose versions the listener does not
/// speak carries `server_remote_protocol_versions`, the lowest and the highest
/// version the listener speaks, and no build. A `v0.6.0` dialer ignores the
/// field and reads the sentence. A `v0.6.0` listener, every older one, and the
/// `v0.7.0` pre-releases leave the field out, which reads as `None`.
///
/// An Attach to a session the secret reaches that cannot be opened is refused
/// with `the session did not answer`. A `v0.5.0` listener refuses it with
/// `this server did not admit the connection`, and a `v0.5.0` dialer reads
/// both sentences the same way.
///
/// In 4, a secret that the listener admits while it holds as many connections as
/// it can is refused with `this server holds as many remote connections as it can;
/// try again when one of them ends`, and a connection that the listener could not
/// check or serve with `this server could not check or serve the connection; try
/// again`. In 3 and older, both are refused with `this server did not admit the
/// connection`.
pub const REMOTE_PROTOCOL: Surface = Surface {
    surface_name: "remote protocol",
    minimum_version: 4,
    maximum_version: 4,
    released_version: Some(3),
};

/// The uploads folder: the folder names and the staging layout under
/// `<state directory>/uploads` on the session machine.
///
/// `v0.7.0` writes 1. A finished upload is the folder
/// `<UTC basic ISO 8601 stamp>-<first 8 hex characters of the upload id>`,
/// such as `20261127T100000Z-3f9a0c1d`, holding the uploaded entries. An
/// upload in progress is the folder `.staging-<64 hex upload id>`, holding the
/// entries as far as they arrived, beside its record file
/// `.staging-<64 hex upload id>.record`. The record is JSON. While the bytes
/// arrive it is `{"Staging": {...}}` with the fields `upload_credential`,
/// `transfer_entries` and `staged_relative_paths`. Once the upload finished
/// it is `{"Finished": {...}}` with the fields `upload_credential`,
/// `transfer_entries`, `finished_folder_name` and `remote_paths`, and it
/// stays until its finished folder is gone. The router's cleanup reads the
/// stamp and the record, and deletes only names of these three shapes.
pub const UPLOAD_FOLDER_FORMAT: Surface = Surface {
    surface_name: "uploads folder format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: Some(1),
};

/// The invite code: the text `koshi invite` prints on one machine and a person
/// carries to another, `koshi-invite/<format>:` followed by base64url text.
///
/// No release before this one prints an invite code.
pub const INVITE_CODE_FORMAT: Surface = Surface {
    surface_name: "invite code format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: None,
};

/// The saved server file: the servers a dialling machine has saved, with the
/// secret and the certificate fingerprint for each.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. This build writes 3. Formats
/// 1 and 2 are converted when the dialling machine opens its saved-server store.
/// At the same point, a saved name with the shape of a secret, 64 lowercase hex
/// characters, which `v0.5.0` writes, is dropped, and the store stays at 3.
///
/// Format 3 holds `server_addresses`, a list of 1 to 16 addresses, where format 2
/// holds the one `server_address`, which becomes the only entry of the list. It
/// also holds `last_reached_address`, the address the last connection opened on,
/// which a server of format 1 or 2 comes without.
/// So does `pending_join`, the invite codes that the server has not answered yet,
/// and `access_end`, when the access to the server ends.
pub const SAVED_SERVER_FORMAT: Surface = Surface {
    surface_name: "saved server file format",
    minimum_version: 1,
    maximum_version: 3,
    released_version: Some(2),
};

/// The remote certificate file: the certificate and private key this machine
/// generated for its remote listener.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. Format 1 is converted when
/// the replacement router starts.
pub const REMOTE_CERTIFICATE_FORMAT: Surface = Surface {
    surface_name: "remote certificate file format",
    minimum_version: 1,
    maximum_version: 2,
    released_version: Some(2),
};

/// The remote access record: the file saying the operator switched remote
/// access on for this machine.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. Format 1 is converted when
/// the replacement router starts.
pub const REMOTE_ACCESS_RECORD_FORMAT: Surface = Surface {
    surface_name: "remote access record format",
    minimum_version: 1,
    maximum_version: 2,
    released_version: Some(2),
};

/// The resume file: the state a session server writes before it replaces its
/// own process image, and the next image reads back.
///
/// `v0.3.0` writes 2, `v0.4.0` writes 3, `v0.5.0` writes 4, `v0.6.0` writes 5,
/// and `v0.7.0` writes 6: format 6 holds each floating pane as a floating pane
/// id, a layout tree, a desired size and a solved size, where format 5 held one
/// pane id with the two sizes. Each client's view of a floating pane, each
/// client's shown floating panes and floating focus, and each detached client's
/// saved view are keyed by floating pane id, and each view holds the client's
/// focus history inside the floating pane and its zoom there. Each tab holds
/// its layout tree directly, and each client solves it at its own pane area. Each client's
/// `color_index` is a number from `0` to `4294967295`, where format 5 held `0`
/// to `255`. No two clients of one session hold the same `color_index`: of
/// the format 5 clients of one session that share an index, the one with the
/// lowest client id keeps it, and each other one takes the lowest index that
/// no client of that session holds. Each saved view holds `color_index` and
/// `label`, the index and label its client held. A saved view of format 5
/// takes `0` and a generated `C-<adjective>-<noun>` label. A client's
/// `Local` origin carries `is_same_user`, and a format 5 client whose origin
/// is `Local` takes `is_same_user: false` until its connection comes back and
/// sets the value it reports. A client's `Remote` origin carries
/// `has_whole_machine_grant`, and a format 5 client whose origin is `Remote`
/// takes `has_whole_machine_grant: false` until its connection comes back and
/// sets the value its grant holds. Each queued notification entry holds
/// `subject`, the client a join or leave notice reports on or the pane an
/// attention raise reports on, and a format 5 entry takes `null`. A queued
/// entry's `source` can be `Program { pane_label }`, and every format 5 entry
/// is `Core`. Each client and each saved view holds
/// `unannounced_arrival`, the arrival notice the session has not posted for
/// that client, and a format 5 client or saved view takes `null`. The saved
/// view store holds `presented_token_hash_by_client_id`, the presented token
/// hash that still stands for each client, and a format 5 store takes an
/// empty map. Each saved view record holds `connection_token_hashes`, where
/// format 5 held one `connection_token_hash`. Each pane record holds
/// `attention`, the reasons the pane waits for a person, one of each kind in
/// priority order, and since when, and a format 5 pane record takes `null`. Each pane record holds
/// `program_status_records`, the OSC 7501 records its programs reported, and
/// a format 5 pane record takes `[]`. Each pane record holds
/// `notified_attention_kinds`, the attention reason kinds the pane posted a
/// notification entry for since a client last attended it, and a format 5
/// pane record takes `[]`. A pane's terminal state holds no
/// device query reply and no shell-integration fact: a pane of format 5 or
/// older drops the ones it held. A pane's open synchronized-output group holds
/// `held_chunk_read_times`, the wall time koshi read each chunk among its
/// bytes. A group of format 5 or older takes one read time for all its bytes:
/// its deadline less 150 ms. A session
/// of format 5 keeps its clients, and the body keeps its saved views and resume-token
/// hashes. Format 5 adds each session's floating panes, each client's view of
/// them, each session's starting tab, each tab's solved tab size, the views
/// detached clients left with the resume-token hashes, and the process IDs of
/// the children closed panes left running. It holds a focus history for each
/// client in each tab, where format 4 held one focused pane, and drops each
/// pane record's lifecycle and close policy. A session of format 4 or older
/// comes back with no client. Format 5 layout trees hold resize deltas that the
/// solve applies after the `preferred` targets, and formats 1 through 4 hold
/// resize deltas applied before them: a restored body of format 4 or older has
/// its resize deltas rewritten from the terminal sizes the header carries. A
/// tab whose sizes give back the rect it was last drawn at keeps every pane's
/// size. In every other tab, the resize delta of each child with a `preferred`
/// target moves onto its trailing-most flexible sibling. Format 5 also adds
/// each session's notification queue, and drops each session's
/// `is_recovery_notice_visible`. A format 4 session gets a queue in a
/// new epoch, which holds one `Error` entry when its
/// `is_recovery_notice_visible` was `true`, and is empty otherwise. Formats 4
/// through 7 use the declared field names in the saved records. Formats 1
/// through 6 pass through the ordered migration steps before they are restored.
///
/// The build being installed states which format it writes. The running server
/// reads that answer before it commits to the swap.
///
/// Format 6 stores each split weight's user resize as
/// `resize_offset_parts_per_million`, in parts per million of the cells the
/// split distributes. A format 5 and older weight's offset, in cells, is
/// converted at the size the tab was last drawn at. Format 6 also stores each pane state's
/// `last_printed_character`.
///
/// Format 7 adds each pane state's hyperlink table, and a 2-byte hyperlink id
/// in the style of every cell that a program linked. A pane state of format 6
/// or older comes back with an empty table, and every cell of it comes back in
/// no link. Format 7 also holds each pane's last typist on the body, as
/// `last_typist_client_id_by_pane_id`, and each pane's last operator, as
/// `last_operator_by_pane_id`; a body of format 6 or older takes empty maps.
/// Format 7 also stores the `last_taken_request_id` of each client and each
/// saved view, the last input the session took; one of format 6 or older takes
/// `0`. Format 7 also stores the `can_pan_panes` of each client; one of format
/// 6 or older takes `false`. Format 7 also stores the `last_pane_area` of each
/// session, the size a new pane takes while no client is attached; one of
/// format 6 or older takes `80x22`. Format 7 also stores the `session_start` of
/// each session, the id and grant of a start from another machine; one of
/// format 6 or older takes `null`. Format 7 also stores each pane state's
/// `is_xtgettcap_request_open`, `xtgettcap_request_bytes` and
/// `is_xtgettcap_request_overflowed`; a pane state of format 6 or older comes
/// back with a closed request, an empty body and no overflow. The
/// `terminal_input` of a synchronized-output group holds `input_state` and
/// `remaining_utf8_continuation_count`; the last 8 bytes that one of format 6
/// or older also holds are not read. Format 7 also stores the `shell_program`
/// of each pane record, the default shell a pane with no spawn spec was started
/// with; one of format 6 or older takes `null`.
pub const RESUME_FORMAT: Surface = Surface {
    surface_name: "resume file format",
    minimum_version: 1,
    maximum_version: 7,
    released_version: Some(6),
};

/// The config schema: the shape of the files under the config directory.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. Format 3 renames the
/// action `core:decline-selected-download` to `core:deny-selected-download`.
/// `koshi serve-session` and `koshi serve-router` migrate older files to
/// version 3 before they read config.
pub const CONFIG_SCHEMA: Surface = Surface {
    surface_name: "config schema",
    minimum_version: 1,
    maximum_version: 3,
    released_version: Some(2),
};

/// The endpoint file: the file each running server writes in the runtime
/// directory to name its control socket, its connection token and its process.
///
/// Format 1 is every endpoint file with no `file_format` field: `v0.4.0` writes
/// `{socket, token, pid}`, and `v0.5.0-pr.1` writes
/// `{socket_address, connection_token, process_id}`. `v0.5.0` to `v0.7.0` write
/// 2, the second shape with `"file_format": 2`. A reader converts a format 1 file in
/// memory and leaves it on disk: the server that wrote it rewrites it in
/// format 2 when it restarts into this build.
pub const ENDPOINT_FILE_FORMAT: Surface = Surface {
    surface_name: "endpoint file format",
    minimum_version: 1,
    maximum_version: 2,
    released_version: Some(2),
};

/// The program file: the file each running server writes beside its endpoint
/// file to name the koshi version it runs and the program file it restarts
/// into.
///
/// `v0.5.0` to `v0.7.0` write 1.
pub const PROGRAM_FILE_FORMAT: Surface = Surface {
    surface_name: "program file format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: Some(1),
};

/// The router resume file: the state a router writes in the runtime
/// directory before it replaces its own process image, and the next image
/// reads back. It holds every forward record, every open forward stream
/// with its byte counts and kept bytes, and every router listener socket,
/// each socket named by a carried descriptor or duplicated handle.
///
/// No release before this one carries this file: a router of an older
/// release holds no forward connection, so its restart into this build
/// carries nothing and writes no record.
pub const ROUTER_RESUME_FORMAT: Surface = Surface {
    surface_name: "router resume file format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: None,
};

/// The forward port lock file: `<port>.lock` in `forward-ports` under the
/// per-user state folder. A koshi forward holds an exclusive lock on it while
/// it listens on that loopback port, and its text names the holder: the
/// format number, the process id and the process start time in nanoseconds
/// after the Unix epoch, such as `1 5000 0`. A holder that lets go of the port
/// empties the file first.
///
/// No release before this one carries this file.
pub const FORWARD_PORT_LOCK_FORMAT: Surface = Surface {
    surface_name: "forward port lock file format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: None,
};

/// The router end log: `router.ends` in the runtime directory, mode 0600.
/// The first line is the format number. Each further line is one end of the
/// router: the time in milliseconds after the Unix epoch, then the hash of
/// the connection token of the router that ended, such as
/// `1700000000000 9f86…`, or `-` for a router that ended before it answered.
///
/// No release before this one carries this file.
pub const ROUTER_END_LOG_FORMAT: Surface = Surface {
    surface_name: "router end log format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: None,
};

/// The write journal file: `<write id>.journal` in
/// `file-service-writes/<owner key>` under the per-user state folder,
/// mode 0600. The owner key is the FNV-1a 64-bit hash of the router's
/// runtime folder path, as 16 lowercase hex digits. An in-place write
/// records the target path, identity, base version, lengths and ranges, and
/// the mode change that opens a read-only target. An open by mode change
/// records the target path, identity and mode change alone, until the old
/// bytes are on disk.
/// `<write id>.staging` holds the uploaded bytes followed by the old
/// bytes in range order. A rename by link records both paths and the
/// source identity. The router holds `journal.lock` in its folder.
/// At startup it also replays other folders it can lock. Unreadable
/// records and unfinished restores stay on disk.
///
/// No release before this one carries this file.
pub const FILE_SERVICE_WRITE_JOURNAL_FORMAT: Surface = Surface {
    surface_name: "file service write journal format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: None,
};

/// The session folder state: `session-folders/<server key>` under the
/// per-user state folder, mode 0700. The folder holds a `format` file
/// whose text is the format number and a newline, an `ids` file with
/// one entry id per reached session machine path, a `served-versions` file
/// with the version of each file with an id that a read or an own change left
/// (JSON lines, one per change), a `cache` folder
/// with the read byte ranges, a `spool` folder and an `outbox` folder,
/// each holding numbered `<n>.meta` (JSON) and `<n>.data` (write log)
/// pairs, a `local-store` folder for viewer-own files, and an
/// `unowned-spool-writes.json` file (JSON) that names the spooled writes no
/// app owns: each file held behind a rename, and each entry id that waits for
/// its quiet time. A write log
/// record starts with one kind byte: `W`, `T`, `S`, `Z`, or `C`. A
/// `format` file holding any other text makes the reader refuse the
/// folder and change nothing in it.
///
/// No release before this one carries this folder.
pub const SESSION_FOLDER_STATE_FORMAT: Surface = Surface {
    surface_name: "session folder state format",
    minimum_version: 1,
    maximum_version: 1,
    released_version: None,
};

/// Every versioned surface this build carries. A surface absent from this list
/// is not checked against the cadence rule.
pub const SURFACES: &[Surface] = &[
    SESSION_PROTOCOL,
    CONTROL_PROTOCOL,
    SUPERVISOR_PROTOCOL,
    TOKEN_STORE_FORMAT,
    REMOTE_PROTOCOL,
    UPLOAD_FOLDER_FORMAT,
    INVITE_CODE_FORMAT,
    SAVED_SERVER_FORMAT,
    REMOTE_CERTIFICATE_FORMAT,
    REMOTE_ACCESS_RECORD_FORMAT,
    RESUME_FORMAT,
    CONFIG_SCHEMA,
    ENDPOINT_FILE_FORMAT,
    PROGRAM_FILE_FORMAT,
    ROUTER_RESUME_FORMAT,
    FORWARD_PORT_LOCK_FORMAT,
    ROUTER_END_LOG_FORMAT,
    FILE_SERVICE_WRITE_JOURNAL_FORMAT,
    SESSION_FOLDER_STATE_FORMAT,
];

impl Surface {
    /// Why this surface's numbers break the cadence rule, or `None` when they
    /// follow it.
    ///
    /// Three checks, in this order. Each names this surface's
    /// [`surface_name`](Self::surface_name).
    ///
    /// 1. `minimum_version` exceeds `maximum_version`: `"the control plane
    ///    accepts 4 at the lowest and 3 at the highest, which is no version at
    ///    all"`.
    /// 2. `maximum_version` is below `released_version`: `"the control plane
    ///    speaks 1, which is below the 2 the last release spoke"`.
    /// 3. `maximum_version` is more than one above `released_version`: `"the
    ///    control plane speaks 4, which is more than one step above the 2 the
    ///    last release spoke"`.
    ///
    /// The first failing check is the one reported. A surface whose
    /// `released_version` is `None` runs check 1 only.
    #[must_use]
    pub fn find_version_problem(&self) -> Option<String> {
        if self.minimum_version > self.maximum_version {
            return Some(format!(
                "the {} accepts {} at the lowest and {} at the highest, which is no version at all",
                self.surface_name, self.minimum_version, self.maximum_version
            ));
        }
        let released_version = self.released_version?;
        if self.maximum_version < released_version {
            return Some(format!(
                "the {} speaks {}, which is below the {} the last release spoke",
                self.surface_name, self.maximum_version, released_version
            ));
        }
        if self.maximum_version - released_version > 1 {
            return Some(format!(
                "the {} speaks {}, which is more than one step above the {} the last release spoke",
                self.surface_name, self.maximum_version, released_version
            ));
        }
        None
    }
}

#[cfg(test)]
mod tests;
