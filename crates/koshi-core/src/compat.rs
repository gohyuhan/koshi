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
/// spoke 4, `v0.6.0` spoke 5, and `v0.7.0` speaks 6. The floor is 6: a peer
/// that speaks 5 is refused at the handshake.
///
/// The following shapes differ between 5 and 6. This build writes version 6 on
/// every session connection:
///
/// - The `SetFloatingPanePinned`, `ToggleFloatingPanePinned`,
///   `SetFloatingPaneMinimized` and `ToggleFloatingPaneMinimized` commands
///   carry the fields that 5's `SetPanePinned`, `TogglePanePinned`,
///   `SetPaneMinimized` and `TogglePaneMinimized` carried. Each acts on the
///   floating pane that holds the pane it names. 6 has none of the four names
///   of 5.
/// - The `FloatingPaneMoved`, `FloatingPanePinChanged` and
///   `FloatingPaneMinimizedChanged` events in a command result carry
///   `pane_ids`: every pane of the floating pane, in layout order. 5 carried
///   one `pane_id`, and named the last two `PanePinChanged` and
///   `PaneMinimizedChanged`.
/// - A floating pane of a `Layout` answer carries `pane_ids`: every pane of the
///   floating pane, in layout order. 5 carried one `pane_id`.
/// - A floating pane of a `Layout` answer carries `floating_pane_id`, the
///   floating pane's id inside its session. A floating pane without it fails
///   to decode. 5 has no such field.
/// - A tab of a painted frame carries its solved tree in `layout_area`:
///   `solved_size`, `pane_slots`, `stack_headers`, `layout_mode`,
///   `is_every_pane_suppressed` and `gap_cell_count`. 5 carried these fields
///   on the tab, with `tab_size` in place of `solved_size`, and read a missing
///   `gap_cell_count` as `0`. 6 refuses a frame with no `gap_cell_count`.
/// - A floating pane slot of a painted frame carries `layout_area`: the
///   floating pane's tree as the viewing client draws it. A slot whose
///   `layout_area` holds no pane slot, or no slot of the slot's `pane_id`,
///   fails to decode.
/// - A minimized floating pane of a painted frame carries `pane_count`: the
///   panes the floating pane holds. A frame with `0` fails to decode.
/// - Each floating pane slot and each shown or minimized floating pane of a
///   painted frame carries `floating_pane_id`, the floating pane's id inside
///   its session. A frame without it fails to decode.
/// - The `CloseFloatingPane` command closes every pane of the floating pane
///   that holds the pane it names.
/// - The `FloatingPaneLayoutChanged` event in a command result carries
///   `pane_ids`: every pane of a floating pane whose tree, or one client's
///   zoom or shown stack member in it, changed, in layout order.
/// - The `DockFloatingPane` command docks every pane of the floating pane
///   that holds the pane it names into a tab, as one subtree with its split
///   weights. 5 has no such command.
/// - A `PlacePane` command with a `Floating` target moves a pane of a
///   floating pane of 2 or more panes into a new floating pane. 5 refused
///   every pane of a floating pane.
/// - The `PanePlacementCommitted` event, in a command result and on the
///   session's event stream, carries `source_pane_ids`: every pane the
///   placement takes from its source, in layout order. 5 carried one
///   `source_pane_id`.
/// - The viewing client of a painted frame carries `color_index`, the index
///   the session gave that client and no other attached client holds. 5 has
///   no such field.
/// - Each client of a `Discovery` answer carries `label` and `color_index`.
///   5 has neither field.
/// - Each pane of a `Discovery` answer carries `layout_area_id`: `Tab` with
///   the id of the tab that holds the pane, or `FloatingPane` with the id of
///   the floating pane that holds it. 5 carried `tab_id`, `null` for a
///   floating pane.
/// - Each client of a `Discovery` answer carries `origin`, and a row without
///   it fails to decode. Its `Local` arm carries `is_same_user`: whether the
///   client runs as the user who started the session. 5 wrote `Local` with no
///   field.
/// - Each client of a `Discovery` answer carries `terminal_focus`:
///   `Unreported`, `Focused` or `Unfocused`, and a row without it fails to
///   decode. 5 has no such field.
/// - The Hello carries `remote_caller`: the caller on another machine the
///   router opened the connection for, with `granted_identity`,
///   `grant_token_hash`, `has_whole_machine_grant` and `transfer_ticket`, or
///   `null`. A Hello without it reads as `null`, so a Hello of 5 still
///   reaches the version check. 5 carried `is_remote` and no such field.
/// - The `Remote` origin of a `Discovery` client carries
///   `has_whole_machine_grant`. 5 wrote `Remote` with no field.
/// - The `OpenUpload`, `OfferDownload`, `OpenDownload`, `RequestDownload`
///   and `DeclineDownload` requests, their answers, the transfer frames that
///   follow an opened transfer or a `DownloadListed` answer, and binary
///   frames of kind 3 move file bytes. `OpenUpload`, `OpenDownload` and
///   `RequestDownload` carry `link_timeout_ms`. From those requests on, the
///   connection carries keepalive frames, binary frames with an empty
///   payload, in both directions, from a side that waits or still finishes
///   steps of its work. 5 has none of them.
/// - The session's event stream carries `DownloadOffered` and
///   `DownloadOfferWithdrawn`. 5 has neither event.
/// - The `Resync` event carries `download_offers`: every pane download
///   offered to the client that has not ended. A `Resync` without it fails
///   to decode. 5 has no such field.
/// - The `Keyboard` and `Paste` requests carry
///   `painted_input_pane_moved_by_others_count`: the move count of the newest
///   frame the client wrote before it read the input. 5 has no such field.
/// - The `fired_action` of the `SubmitCommand` and `ConfirmPanePlacement`
///   requests is an object of `action_reference` and
///   `painted_input_pane_moved_by_others_count`. 5 carried the action
///   reference alone.
/// - The `Attach` request carries `painted_input_view`: the input fields of
///   the newest frame the caller painted on an earlier connection, or `null`.
///   5 has no such field.
/// - The viewing client of a painted frame carries `typed_pane_id`,
///   `input_pane_moved_by_others_count`, `dropped_input_request_count` and
///   `last_settled_lock_command_id`. 5 has the first three nowhere, and
///   carried the last as `last_applied_lock_command_id`.
/// - A `CommandRejected` event can carry the reject reason `ViewChanged`. 5
///   has no such reason.
/// - The `Attach` request carries `is_viewer_local_input_mode_on`: whether the
///   caller keeps its keys in a local input mode. 5 has no such field.
/// - The `SetViewerLocalInputMode` request says whether an attached client
///   keeps its keys in a local input mode. While it is on, every other
///   client's frame names no `typed_pane_id` for that client. 5 has no such
///   request.
/// - The session of a painted frame carries `peers`: every other attached
///   client, with its `client_id`, `color_index`, `typed_pane_id` and
///   `recent_input_pane_ids`. A frame without it, or a peer without
///   `recent_input_pane_ids`, fails to decode. 5 has no such field.
/// - A notification entry carries `subject`: `Client` with the client a
///   join or leave notice reports on, `Pane` with the pane and the reason
///   kind of an attention raise, or `null` for every other entry. 5 has no
///   such field.
/// - A `NotificationPosted` that carries the id of an entry posted before, at
///   a higher `repeat_count`, can carry another `text` and `subject`: a `disconnected` or `reconnected` notice that
///   takes the place of the same terminal's opposite notice. The client keeps
///   the newest fields under that id.
/// - The `AttachAnswerReceived` request says that the client read the
///   `Attached` answer to its `Attach`. Until it arrives, the session sends
///   the client no frame, event or host write, and any request other than it,
///   `Ping` and `Leaving` ends the connection. 5 has no such request.
/// - The `TerminalFocus` request says whether the terminal the client runs in
///   has keyboard focus. 5 has no such request.
/// - The session's event stream carries `PaneAttentionRaised` and
///   `PaneAttentionCleared`: a pane that began or stopped waiting for a
///   person. 5 has neither event.
/// - The session's event stream carries `PaneRemoved` with the `pane_id` of
///   a pane that closed. 5 has no such event.
/// - The `Attached` answer and the `Resync` event carry `held_panes`: every
///   pane the session holds, each with its `pane_id` and `is_waiting`. An
///   answer or a `Resync` without it fails to decode. 5 has no such field.
/// - A painted frame says which panes wait for a person: the session carries
///   `waiting_pane_count`, each tab entry `has_waiting_pane`, each pane
///   `is_waiting`, and each minimized floating pane `is_waiting`. A frame
///   without one of them fails to decode. 5 has none of the four.
/// - Each pane of a `Discovery` answer carries `attention`: the reason kind
///   and the start of the pane's wait for a person, or `null`. A row without
///   it fails to decode. 5 has no such field.
/// - The reason of a `PaneAttentionRaised` and the reason kind of a
///   `Discovery` pane's `attention` can be `ProgramBlocked`, `ProgramDone` or
///   `ProgramFailed`: a program status record of the pane moved into
///   `blocked`, `done` or `error`. 5 has none of the three.
/// - Each pane of a `Discovery` answer carries `program_status`: the state,
///   the blocked kind, the progress and the app name of the pane's root
///   program status record, or `null`. A row without it fails to decode. 5
///   has no such field.
/// - A notification entry's `source` can be `Program { pane_label }`: an
///   entry a program in a pane raised, shown under its pane label. 5 has only
///   `Core`.
/// - Each floating pane of a `Layout` answer carries `layout_tree`, its
///   split tree, in place of `pane_ids`. An entry without it fails to
///   decode. 5 carries `pane_ids` alone.
/// - Each split weight carries `resize_offset_parts_per_million`: the user
///   resize as parts per million of the cells the split distributes. A
///   weight without it fails to decode. 5 carried the offset in whole cells.
///
/// A restart request the session reads and refuses is answered with the
/// `RequestFailed` code and a sentence naming what stopped the restart. A
/// `v0.5.0-pr.1` session, which also speaks 4, and a `v0.4.0` session answer
/// it with the `MalformedRequest` code and the same kind of sentence.
pub const SESSION_PROTOCOL: Surface = Surface {
    surface_name: "session protocol",
    minimum_version: 6,
    maximum_version: 6,
    released_version: Some(6),
};

/// The control plane: what a caller and the router speak over the router's
/// socket.
///
/// `v0.4.0` speaks 2. `v0.5.0`, `v0.6.0` and `v0.7.0` speak 3. The floor is 3.
///
/// The `Hello` answer carries `process_image_id`: the id of the answering
/// router's process image, which a restart into a new image changes. A
/// `v0.5.0` router leaves it out, and a `v0.5.0` caller ignores it.
///
/// The `RemoteStatus` answer carries `config_file_path`: the `koshi.kdl` the
/// answering router read when it started. A `v0.5.0` router leaves it out,
/// which reads as `None`, and a `v0.5.0` caller ignores it.
///
/// A request the router reads and refuses, other than one naming a session it
/// does not have, is answered with the `RequestFailed` code. A `v0.5.0-pr.1`
/// router, which also speaks 3, and a `v0.4.0` router answer it with the
/// `MalformedRequest` code.
pub const CONTROL_PROTOCOL: Surface = Surface {
    surface_name: "control plane",
    minimum_version: 3,
    maximum_version: 3,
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

/// The remote access token store: the file this machine keeps its grants in.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. Format 1 is converted
/// before the token store is opened.
pub const TOKEN_STORE_FORMAT: Surface = Surface {
    surface_name: "token store format",
    minimum_version: 1,
    maximum_version: 2,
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
/// The following frames are in 4 and not in 3:
///
/// - `ForwardHello` opens a forward connection: it names the remote
///   protocol versions, a forward credential, and, on a return dial, the
///   resume token of the last `ForwardAdmitted` with the written byte
///   count of each stream the client still holds.
/// - `ForwardAdmitted` answers a `ForwardHello`: it carries the settled
///   remote protocol version, a new resume token, and, when the router took
///   a returning connection back, the written byte count of each stream it
///   still holds.
/// - The frames a forward connection carries after its `ForwardAdmitted`:
///   stream open, opened, and refusal frames, window grants, end-of-input
///   and reset frames, data frames, and the viewer's `Goodbye`.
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

/// The saved server file: the servers a dialling machine has saved, with the
/// secret and the certificate fingerprint for each.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. Format 1 is converted when
/// the dialling machine opens its saved-server store. At the same point, a saved
/// name with the shape of a secret, 64 lowercase hex characters, which
/// `v0.5.0` writes, is dropped, and the store stays at 2.
pub const SAVED_SERVER_FORMAT: Surface = Surface {
    surface_name: "saved server file format",
    minimum_version: 1,
    maximum_version: 2,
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
/// no link.
pub const RESUME_FORMAT: Surface = Surface {
    surface_name: "resume file format",
    minimum_version: 1,
    maximum_version: 7,
    released_version: Some(6),
};

/// The config schema: the shape of the files under the config directory.
///
/// `v0.4.0` writes 1. `v0.5.0` to `v0.7.0` write 2. `koshi serve-session` and
/// `koshi serve-router` migrate version 1 files to version 2 before they read
/// config.
pub const CONFIG_SCHEMA: Surface = Surface {
    surface_name: "config schema",
    minimum_version: 1,
    maximum_version: 2,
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

/// Every versioned surface this build carries. A surface absent from this list
/// is not checked against the cadence rule.
pub const SURFACES: &[Surface] = &[
    SESSION_PROTOCOL,
    CONTROL_PROTOCOL,
    SUPERVISOR_PROTOCOL,
    TOKEN_STORE_FORMAT,
    REMOTE_PROTOCOL,
    UPLOAD_FOLDER_FORMAT,
    SAVED_SERVER_FORMAT,
    REMOTE_CERTIFICATE_FORMAT,
    REMOTE_ACCESS_RECORD_FORMAT,
    RESUME_FORMAT,
    CONFIG_SCHEMA,
    ENDPOINT_FILE_FORMAT,
    PROGRAM_FILE_FORMAT,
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
