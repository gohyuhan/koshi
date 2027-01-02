//! The paste upload of one attachment. A paste that names files of this
//! machine, an empty paste while the clipboard holds an image, and
//! `core:upload-clipboard-image` each upload files to the machine of a session
//! whose programs cannot read this machine's files: a session on a server, or
//! a session that another account of this machine runs. The path of each
//! upload is then pasted where the files were named.
//!
//! One upload runs at a time ([`UploadFlow`]), in these steps:
//!
//! 1. **Classify.** A worker checks that every named path is a file or a
//!    folder, then compares the paste with the clipboard text, by a deadline
//!    of [`PASTE_CLASSIFY_DURATION`]. A paste equal to the clipboard text, or
//!    naming a path that is no file or folder, goes up as text. For an image,
//!    the worker reads the clipboard image instead.
//! 2. **Ask.** With `ask-before-upload #true`, a classify that did not finish,
//!    or a clipboard that could not be read, the question card asks
//!    (`file-upload-question`). `Enter` uploads, and `Esc` pastes the text.
//! 3. **Count.** The worker lists every file and folder
//!    ([`build_transfer_inventory`]). An upload that the person chose before the
//!    count ended starts when it ends.
//! 4. **Upload.** A second worker sends the bytes on a transfer connection
//!    ([`send_upload`]), and the progress card shows
//!    (`file-upload-progress`). `Esc` stops it.
//! 5. **Paste.** The paste goes up with each file word replaced by its remote
//!    path ([`rewrite_paste_with_remote_paths`]), under the move count of the
//!    original paste, and one notice names the remote path.
//!
//! From the paste until the flow ends, every key, binding and paste is held in
//! the flow's [`InputHold`]. The hold goes up in order right after the paste
//! that ends the flow. A stop or a failure drops it and says how many inputs
//! were dropped.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use koshi_core::byte_count::format_byte_count;
use koshi_core::ids::SessionId;
use koshi_core::notification::NotificationSeverity;
use koshi_core::text::sanitize_reported_text;
use koshi_core::utc_time::format_utc_basic_stamp;
use koshi_ipc::protocol::{ConnectionToken, IpcRequestKind};
use koshi_ipc::router::SessionSelector;
use koshi_ipc::transfer::{OsFamily, TransferEntryKind, TransferId, TransferStop};
use koshi_ipc::transport::{FrameReader, FrameWriter, WorkProgress, MAX_FRAME_BYTE_COUNT};
use koshi_link::error::CliError;
use koshi_link::ipc_client;
use koshi_link::remote_client::{open_ticket_transfer_connection, DialError, SavedServerHandle};
use koshi_link::talk;
use koshi_link::upload_sender::{send_upload, UploadSendError};
use koshi_renderer::prompt_card::PromptCardKind;
use koshi_renderer::snapshot::MouseFrame;
use koshi_runtime::attempt_progress::AttemptProgress;
use koshi_runtime::transfer_inventory::{
    build_held_bytes_inventory, build_transfer_inventory, TransferInventory, TransferInventoryError,
};
use koshi_runtime::transfer_sender::TransferSendError;

use crate::paste_classifier::{
    find_pasted_paths, format_quoted_path, has_windows_shell_expanded_character,
    is_paste_the_clipboard_text, rewrite_paste_with_remote_paths, PastedPath, WordQuoting,
};
use crate::{Client, FileUploadAction};
use koshi_host::clipboard_reader::{read_clipboard_png, read_clipboard_text};

use super::{hold_input_in, roll_back_held_lock_commands, HeldInput, Incoming, InputHold, Uplink};

mod terminal_drop;

use terminal_drop::{
    format_drag_and_drop_message, DropOperation, TerminalDropStep, ACCEPTED_DROP_MIME_TYPES,
};

#[cfg(test)]
mod tests;

/// How long a paste is classified before the question card asks: 2 seconds.
const PASTE_CLASSIFY_DURATION: Duration = Duration::from_secs(2);

/// The least time between two progress reports of one upload worker: 250 ms.
const UPLOAD_PROGRESS_REPORT_INTERVAL_DURATION: Duration = Duration::from_millis(250);

/// How long an attempt must run before the progress card shows its byte rate:
/// 1 second.
const MIN_BYTE_RATE_DURATION: Duration = Duration::from_secs(1);

/// Where an upload goes: the machine of a session whose programs cannot read
/// this machine's files.
#[derive(Debug, Clone)]
pub(super) enum UploadDestination {
    /// A session on a server, reached through a transfer connection that
    /// presents this attach's transfer ticket ([`Uplink::transfer_ticket`]).
    Remote(RemoteSession),
    /// A session that another account of this machine runs, reached through
    /// its socket with its endpoint token.
    OtherAccount {
        /// This user's runtime directory.
        runtime_directory: PathBuf,
        /// The shared directory that advertises the session.
        shared_sessions_base_directory: Option<PathBuf>,
        /// The session the attach joined.
        session_id: SessionId,
        /// The account that runs the session.
        owner_user_id: u32,
    },
}

/// A session on a server, as a transfer connection reaches it.
#[derive(Debug, Clone)]
pub(super) struct RemoteSession {
    /// The saved server that serves the session.
    pub(super) saved_server_handle: SavedServerHandle,
    /// The session the attach joined.
    pub(super) session_id: SessionId,
}

/// The paste upload of one attachment: where uploads go, and the one upload
/// that runs.
#[derive(Debug)]
pub(super) struct PasteUpload {
    /// Where uploads go, or `None` for a session of this account on this
    /// machine, whose programs read this machine's files: no paste is
    /// classified.
    upload_destination: Option<UploadDestination>,
    /// The loop's channel, which the workers report on.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// The serial the next flow takes. Worker events name their flow's serial,
    /// and events of an ended flow are dropped.
    next_upload_serial: u64,
    /// The upload that runs, or `None`.
    upload_flow: Option<UploadFlow>,
    /// Where the drop that the outer terminal reports stands.
    terminal_drop_step: TerminalDropStep,
    /// The drag-and-drop messages queued for the outer terminal, oldest first
    /// ([`take_host_reply_bytes`](Self::take_host_reply_bytes)).
    host_reply_bytes: Vec<u8>,
}

/// What one flow uploads from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PasteSource {
    /// A bracketed paste that names files of this machine.
    Paste {
        /// The paste, exactly as the outer terminal delivered it.
        pasted_text: String,
        /// The words of the paste that name files, in paste order.
        pasted_paths: Vec<PastedPath>,
        /// The move count of the frame on the screen when the paste was read.
        painted_input_pane_moved_by_others_count: u64,
    },
    /// Files and folders that the outer terminal dropped through the kitty
    /// drag-and-drop protocol, written as one paste of their quoted paths.
    TerminalDrop {
        /// The quoted paths, separated by spaces, as a paste of them reads.
        pasted_text: String,
        /// The words of `pasted_text`, one per dropped path, in drop order.
        pasted_paths: Vec<PastedPath>,
        /// The move count of the frame on the screen when the drop was read.
        painted_input_pane_moved_by_others_count: u64,
    },
    /// An empty bracketed paste: the clipboard image is read.
    EmptyPaste {
        /// The move count of the frame on the screen when the paste was read.
        painted_input_pane_moved_by_others_count: u64,
    },
    /// `core:upload-clipboard-image`: the clipboard image is read.
    ClipboardImageAction {
        /// The move count of the frame the binding was typed against.
        painted_input_pane_moved_by_others_count: u64,
    },
}

impl PasteSource {
    /// The move count the paste that ends the flow carries.
    fn get_painted_input_pane_moved_by_others_count(&self) -> u64 {
        match self {
            PasteSource::Paste {
                painted_input_pane_moved_by_others_count,
                ..
            }
            | PasteSource::TerminalDrop {
                painted_input_pane_moved_by_others_count,
                ..
            }
            | PasteSource::EmptyPaste {
                painted_input_pane_moved_by_others_count,
            }
            | PasteSource::ClipboardImageAction {
                painted_input_pane_moved_by_others_count,
            } => *painted_input_pane_moved_by_others_count,
        }
    }

    /// The text that goes up when the flow pastes no remote path: the paste as
    /// it was, the quoted paths of a drop, an empty paste, or `None` for the
    /// action, which pastes nothing.
    fn find_unchanged_paste_text(&self) -> Option<&str> {
        match self {
            PasteSource::Paste { pasted_text, .. }
            | PasteSource::TerminalDrop { pasted_text, .. } => Some(pasted_text),
            PasteSource::EmptyPaste { .. } => Some(""),
            PasteSource::ClipboardImageAction { .. } => None,
        }
    }
}

/// Where one flow stands.
#[derive(Debug)]
enum UploadStep {
    /// The worker classifies the paste or reads the clipboard image. The
    /// question card asks once `classify_deadline` passes.
    Classifying {
        /// When the classify gives up.
        classify_deadline: Instant,
    },
    /// The question card asks.
    Asking {
        /// Whether the person chose to upload before the count ended.
        is_upload_chosen: bool,
    },
    /// The progress card shows.
    Uploading {
        /// The attempt that runs or waits.
        upload_attempt: UploadAttempt,
    },
    /// The flow ended while the attachment held no link. Its paste, then the
    /// held input, go up on the next link.
    WaitingToPaste {
        /// What goes up.
        flow_ending: FlowEnding,
    },
}

/// What goes up when a flow ends.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FlowEnding {
    /// The paste as it was, an empty paste, or nothing for the action.
    UnchangedPaste,
    /// The paste with each file word replaced by its remote path.
    RemotePaths {
        /// The final path of each top-level entry.
        remote_paths: Vec<String>,
    },
}

/// The attempt of an upload that the progress card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UploadAttempt {
    /// The count has not ended.
    WaitingForCount,
    /// A worker sends the bytes.
    Running {
        /// When the attempt started.
        attempt_started_at: Instant,
        /// The bytes the session held when the attempt started.
        attempt_start_held_byte_count: u64,
        /// The other transfers that the server said run, while the attempt
        /// waits for one of them to end, or `None`.
        running_transfer_count: Option<u32>,
    },
    /// The transfer connection ended, and the attempt waits for a new link.
    WaitingForLink {
        /// While the attachment holds a link: when the upload fails with
        /// `error_detail` if the link still has not dropped. `None` while the
        /// attachment holds no link.
        give_up_at: Option<Instant>,
        /// What ended the last attempt.
        error_detail: String,
    },
}

/// The one upload that runs.
#[derive(Debug)]
struct UploadFlow {
    /// The serial its worker events name.
    upload_serial: u64,
    /// What it uploads from.
    paste_source: PasteSource,
    /// What the card and the notices call it: `shot.png`, or `shot.png and 2
    /// more`.
    upload_subject: String,
    /// Where it stands.
    upload_step: UploadStep,
    /// The files and folders it uploads, or `None` before the count ended.
    upload_inventory: Option<Arc<TransferInventory>>,
    /// The id every attempt opens the upload under, made by the first attempt.
    upload_id: Option<TransferId>,
    /// The bytes the session holds, as the last report said.
    held_byte_count: u64,
    /// Stops every worker of the flow, and shuts down the socket of the
    /// attempt that runs.
    transfer_stop: Arc<TransferStop>,
    /// The input held since the paste, oldest first, or `None` once more was
    /// typed than [`InputHold`] holds.
    input_hold: Option<InputHold>,
    /// The keys, bindings and pastes typed since the paste, those the hold
    /// dropped included.
    typed_input_count: usize,
}

/// What a worker reports on the loop's channel.
#[derive(Debug)]
pub(super) enum PasteUploadEvent {
    /// The classify ended.
    Classified {
        /// The flow's serial.
        upload_serial: u64,
        /// What the paste is.
        paste_class: PasteClass,
    },
    /// The count ended.
    Counted {
        /// The flow's serial.
        upload_serial: u64,
        /// The files and folders, or why there are none.
        inventory_result: Result<TransferInventory, TransferInventoryError>,
    },
    /// The session holds more bytes.
    BytesHeld {
        /// The flow's serial.
        upload_serial: u64,
        /// The bytes the session holds.
        held_byte_count: u64,
    },
    /// The server holds the transfer connection back while other transfers
    /// of the attach run.
    TransferWaiting {
        /// The flow's serial.
        upload_serial: u64,
        /// The transfers that run.
        running_transfer_count: u32,
    },
    /// An attempt ended.
    AttemptEnded {
        /// The flow's serial.
        upload_serial: u64,
        /// The link serial the attempt started under
        /// ([`Uplink::link_serial`]).
        link_serial: u64,
        /// The final paths, or why the attempt ended.
        attempt_result: Result<Vec<String>, UploadAttemptError>,
    },
}

/// What the classify found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PasteClass {
    /// The paste is text: a word is no file or folder, or the paste equals the
    /// clipboard text. For an image: the clipboard holds no image.
    Text,
    /// The paste is a drop, or the clipboard holds an image.
    Drop,
    /// The clipboard could not be read.
    Unknown {
        /// Why, as the reader said it.
        error_detail: String,
    },
}

/// Why one upload attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UploadAttemptError {
    /// The transfer connection could not be opened or ended. An attempt on a
    /// new connection resumes from the bytes the session holds.
    ConnectionLost {
        /// What ended it.
        error_detail: String,
        /// Whether the attempt moved bytes before it ended
        /// ([`AttemptProgress`]).
        has_moved_bytes: bool,
    },
    /// The upload cannot go on.
    Failed {
        /// Why.
        error_detail: String,
    },
    /// The stop flag was set.
    Stopped,
}

impl PasteUpload {
    /// A paste upload with no flow, uploading to `upload_destination`, whose
    /// workers report on `incoming_sender`. It
    /// queues the drop registration `t=a;text/uri-list text/plain` for the
    /// outer terminal when `upload_destination` is `Some`, and nothing when it
    /// is `None`.
    pub(super) fn from_destination(
        upload_destination: Option<UploadDestination>,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Self {
        let host_reply_bytes = match upload_destination {
            Some(_) => format_drag_and_drop_message("t=a", &ACCEPTED_DROP_MIME_TYPES.join(" ")),
            None => Vec::new(),
        };
        PasteUpload {
            upload_destination,
            incoming_sender,
            next_upload_serial: 0,
            upload_flow: None,
            terminal_drop_step: TerminalDropStep::Idle,
            host_reply_bytes,
        }
    }

    /// End the connection of the running attempt. The attempt ends as a lost
    /// connection.
    pub(super) fn end_attempt_connection(&self) {
        if let Some(upload_flow) = &self.upload_flow {
            upload_flow.transfer_stop.end_attempt_connection();
        }
    }

    /// Whether an upload runs.
    pub(super) fn is_uploading(&self) -> bool {
        self.upload_flow.is_some()
    }

    /// Whether a flow holds every key, binding and paste.
    pub(super) fn is_holding_input(&self) -> bool {
        self.upload_flow.is_some()
    }

    /// How long until the flow's next deadline: the classify deadline, or the
    /// moment a lost transfer connection fails the upload. `None` with no
    /// deadline.
    pub(super) fn compute_next_wakeup(&self, current_time: Instant) -> Option<Duration> {
        let upload_flow = self.upload_flow.as_ref()?;
        let next_deadline = match &upload_flow.upload_step {
            UploadStep::Classifying { classify_deadline } => *classify_deadline,
            UploadStep::Uploading {
                upload_attempt:
                    UploadAttempt::WaitingForLink {
                        give_up_at: Some(give_up_at),
                        ..
                    },
            } => *give_up_at,
            _ => return None,
        };
        Some(next_deadline.saturating_duration_since(current_time))
    }

    /// The source of a flow that `pasted_text` starts, read against the frame
    /// whose move count is `painted_input_pane_moved_by_others_count`: an empty
    /// paste, or a paste whose every word is an absolute path
    /// ([`find_pasted_paths`]). `None` with no upload destination, and for any
    /// other paste.
    fn find_paste_source(
        &self,
        pasted_text: &str,
        painted_input_pane_moved_by_others_count: u64,
    ) -> Option<PasteSource> {
        self.upload_destination.as_ref()?;
        if pasted_text.is_empty() {
            return Some(PasteSource::EmptyPaste {
                painted_input_pane_moved_by_others_count,
            });
        }
        let pasted_paths = find_pasted_paths(pasted_text, OsFamily::get_own())?;
        Some(PasteSource::Paste {
            pasted_text: pasted_text.to_string(),
            pasted_paths,
            painted_input_pane_moved_by_others_count,
        })
    }
}

impl Drop for PasteUpload {
    /// Stop the workers of the flow that runs.
    fn drop(&mut self) {
        if let Some(upload_flow) = &self.upload_flow {
            upload_flow.transfer_stop.stop();
        }
    }
}

impl Uplink {
    /// Send `pasted_text`, read against the frame whose move count is
    /// `painted_input_pane_moved_by_others_count`, or start a flow over it:
    ///
    /// - while a flow holds input, the paste is held;
    /// - an empty paste, and a paste whose every word is an absolute path,
    ///   start a flow when uploads have a destination
    ///   ([`begin_upload_flow`](Self::begin_upload_flow));
    /// - every other paste goes to the pane
    ///   ([`send_pane_paste`](Self::send_pane_paste)).
    ///
    /// While an input waits for the answer to the question before an Enter, the
    /// paste waits behind it.
    ///
    /// `mouse_frame` names the session the card names.
    pub(super) fn submit_paste(
        &mut self,
        client: &mut Client,
        pasted_text: String,
        painted_input_pane_moved_by_others_count: u64,
        mouse_frame: Option<&MouseFrame>,
    ) {
        if self.paste_upload.is_holding_input() {
            self.hold_upload_input(
                client,
                HeldInput::Paste {
                    pasted_text,
                    painted_input_pane_moved_by_others_count,
                },
            );
            return;
        }
        if self.is_input_withheld() {
            self.send_pane_paste(
                client,
                pasted_text,
                painted_input_pane_moved_by_others_count,
            );
            return;
        }
        match self
            .paste_upload
            .find_paste_source(&pasted_text, painted_input_pane_moved_by_others_count)
        {
            Some(paste_source) => self.begin_upload_flow(client, paste_source, mouse_frame),
            None => self.send_pane_paste(
                client,
                pasted_text,
                painted_input_pane_moved_by_others_count,
            ),
        }
    }

    /// Send `pasted_text` to the pane, through the check of the line
    /// ([`withhold_line_running_input`](Self::withhold_line_running_input)).
    pub(super) fn send_pane_paste(
        &mut self,
        client: &mut Client,
        pasted_text: String,
        painted_input_pane_moved_by_others_count: u64,
    ) {
        let pane_paste = HeldInput::Paste {
            pasted_text,
            painted_input_pane_moved_by_others_count,
        };
        if let Some(sent_paste) = self.withhold_line_running_input(client, pane_paste) {
            self.send_checked_input(client, sent_paste);
        }
    }

    /// Hold `held_input` in the flow's hold, oldest first
    /// ([`hold_input_in`]). The first input past what the hold takes drops
    /// everything held, and every input after it, and posts one `Warning`. Each
    /// dropped lock command puts back the lock mode it changed. Holds nothing
    /// with no flow.
    pub(super) fn hold_upload_input(&mut self, client: &mut Client, held_input: HeldInput) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            roll_back_held_lock_commands(client, std::slice::from_ref(&held_input));
            return;
        };
        upload_flow.typed_input_count += count_held_inputs(&held_input);
        let has_prior_input_hold = upload_flow.input_hold.is_some();
        let dropped_inputs = hold_input_in(&mut upload_flow.input_hold, held_input);
        roll_back_held_lock_commands(client, &dropped_inputs);
        if has_prior_input_hold && upload_flow.input_hold.is_none() {
            client.post_core_notification(
                NotificationSeverity::Warning,
                "Everything typed after the paste was dropped. More was typed during the upload than koshi holds.",
                NonZeroU32::MIN,
                SystemTime::now(),
            );
        }
    }

    /// Send one input of this viewer to the session:
    ///
    /// - into the flow's hold while a flow holds input;
    /// - into the hold for the next link while no link stands
    ///   ([`hold_offline_input`](Self::hold_offline_input));
    /// - a paste through [`submit_paste`](Self::submit_paste);
    /// - every other input through the check of the line
    ///   ([`withhold_line_running_input`](Self::withhold_line_running_input)),
    ///   then as [`send_checked_input`](Self::send_checked_input) sends it.
    ///
    /// A paste or a binding that starts a flow makes every input after it wait
    /// in that flow's hold.
    pub(super) fn send_held_input(&mut self, client: &mut Client, held_input: HeldInput) {
        if self.paste_upload.is_holding_input() {
            self.hold_upload_input(client, held_input);
            return;
        }
        if !self.is_linked {
            self.hold_offline_input(client, held_input);
            return;
        }
        if let HeldInput::Paste {
            pasted_text,
            painted_input_pane_moved_by_others_count,
        } = held_input
        {
            self.submit_paste(
                client,
                pasted_text,
                painted_input_pane_moved_by_others_count,
                None,
            );
            return;
        }
        if let Some(sent_input) = self.withhold_line_running_input(client, held_input) {
            self.send_checked_input(client, sent_input);
        }
    }

    /// Send `checked_input` with no further check: the keys as one
    /// [`IpcRequestKind::Keyboard`], a binding's plan through
    /// [`Uplink::run_dispatch_plan`] with no painted frame, a lock command as
    /// `SetLockMode` under its own id, which `client` then waits for, and a
    /// paste as one [`IpcRequestKind::Paste`]. A paste over
    /// [`MAX_FRAME_BYTE_COUNT`] on the wire sends nothing and posts a
    /// `Warning`.
    pub(super) fn send_checked_input(&mut self, client: &mut Client, checked_input: HeldInput) {
        match checked_input {
            HeldInput::Keyboard {
                key_inputs,
                painted_input_pane_moved_by_others_count,
            } => {
                self.send_request(IpcRequestKind::Keyboard {
                    key_inputs,
                    painted_input_pane_moved_by_others_count,
                });
            }
            HeldInput::FiredBinding {
                dispatch_plan,
                fired_action,
            } => {
                self.run_dispatch_plan(client, dispatch_plan, None, &fired_action);
            }
            HeldInput::LockCommand {
                lock_command_id,
                lock_mode,
                fired_action,
                ..
            } => {
                self.submit_key_binding_command(
                    client,
                    lock_command_id,
                    super::build_set_lock_mode_command(lock_mode),
                    Some(&fired_action),
                );
                client.set_pending_lock_command_id(Some(lock_command_id));
            }
            HeldInput::Paste {
                pasted_text,
                painted_input_pane_moved_by_others_count,
            } => {
                if is_paste_over_frame_cap(&pasted_text) {
                    client.post_core_notification(
                        NotificationSeverity::Warning,
                        "The paste is larger than 16 MiB. Nothing was pasted. Paste it in smaller parts.",
                        NonZeroU32::MIN,
                        SystemTime::now(),
                    );
                    return;
                }
                self.send_request(IpcRequestKind::Paste {
                    pasted_text,
                    painted_input_pane_moved_by_others_count,
                    input_sequence: None,
                });
            }
        }
    }

    /// Drop every input the flow holds, and count it as lost
    /// ([`LostInput`](super::LostInput)). The flow goes on, and holds the input
    /// typed from here on. Each dropped lock command puts back the lock mode it
    /// changed. Does nothing with no flow, and with a flow that holds nothing.
    pub(super) fn lose_upload_hold(&mut self, client: &mut Client) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        let Some(input_hold) = upload_flow.input_hold.as_mut() else {
            return;
        };
        let lost_inputs = std::mem::take(input_hold).held_inputs;
        upload_flow.typed_input_count = 0;
        for held_input in &lost_inputs {
            self.lost_input.add_held_input(held_input);
        }
        roll_back_held_lock_commands(client, &lost_inputs);
    }

    /// Run `file_upload_action`, typed against the frame whose move count is
    /// `painted_input_pane_moved_by_others_count`:
    ///
    /// - `UploadPastedFiles` on the question card starts the upload, or, before
    ///   the count ends, starts it once the count ends;
    /// - `PastePastedText` on the question card sends the paste as it was;
    /// - `StopFileUpload` on the progress card stops the upload;
    /// - `UploadClipboardImage` starts a flow over the clipboard image, and
    ///   with no upload destination posts the `Warning`
    ///   `core:upload-clipboard-image uploads only to a session that another
    ///   machine or another account runs.`.
    ///
    /// An action whose card does not show changes nothing.
    pub(super) fn run_file_upload_action(
        &mut self,
        client: &mut Client,
        file_upload_action: FileUploadAction,
        painted_input_pane_moved_by_others_count: u64,
        mouse_frame: Option<&MouseFrame>,
    ) {
        match file_upload_action {
            FileUploadAction::UploadPastedFiles => self.choose_upload(client),
            FileUploadAction::PastePastedText => {
                if self.find_upload_step_kind() == Some(PromptCardKind::FileUploadQuestion) {
                    self.end_flow_with_unchanged_paste(client);
                }
            }
            FileUploadAction::StopFileUpload => {
                if self.find_upload_step_kind() == Some(PromptCardKind::FileUploadProgress) {
                    self.drop_upload_flow(client, None);
                }
            }
            FileUploadAction::UploadClipboardImage => {
                if self.paste_upload.upload_destination.is_none() {
                    client.post_core_notification(
                        NotificationSeverity::Warning,
                        "core:upload-clipboard-image uploads only to a session that another machine or another account runs.",
                        NonZeroU32::MIN,
                        SystemTime::now(),
                    );
                    return;
                }
                if self.paste_upload.is_holding_input() {
                    return;
                }
                self.begin_upload_flow(
                    client,
                    PasteSource::ClipboardImageAction {
                        painted_input_pane_moved_by_others_count,
                    },
                    mouse_frame,
                );
            }
        }
    }

    /// The card the flow's step shows: the question card while it asks, the
    /// progress card while it uploads or waits to paste, and `None` while it
    /// classifies or with no flow.
    fn find_upload_step_kind(&self) -> Option<PromptCardKind> {
        match self.paste_upload.upload_flow.as_ref()?.upload_step {
            UploadStep::Classifying { .. } => None,
            UploadStep::Asking { .. } => Some(PromptCardKind::FileUploadQuestion),
            UploadStep::Uploading { .. }
            | UploadStep::WaitingToPaste {
                flow_ending: FlowEnding::RemotePaths { .. },
            } => Some(PromptCardKind::FileUploadProgress),
            UploadStep::WaitingToPaste {
                flow_ending: FlowEnding::UnchangedPaste,
            } => None,
        }
    }

    /// Start a flow over `paste_source`: hold every input from here on, and
    /// start the worker that classifies the paste or reads the clipboard image.
    /// A worker that cannot start ends the flow at once: the paste goes up as
    /// it was, and the action posts the failure.
    fn begin_upload_flow(
        &mut self,
        client: &mut Client,
        paste_source: PasteSource,
        mouse_frame: Option<&MouseFrame>,
    ) {
        self.note_session_name(mouse_frame);
        let upload_serial = self.paste_upload.next_upload_serial;
        self.paste_upload.next_upload_serial += 1;
        let transfer_stop = Arc::new(TransferStop::default());
        let classify_deadline = Instant::now() + PASTE_CLASSIFY_DURATION;
        let incoming_sender = self.paste_upload.incoming_sender.clone();
        let (upload_subject, spawn_result) = match &paste_source {
            PasteSource::Paste {
                pasted_text,
                pasted_paths,
                ..
            }
            | PasteSource::TerminalDrop {
                pasted_text,
                pasted_paths,
                ..
            } => {
                let should_compare_clipboard = matches!(paste_source, PasteSource::Paste { .. });
                let local_paths: Vec<PathBuf> = pasted_paths
                    .iter()
                    .map(|pasted_path| pasted_path.local_path.clone())
                    .collect();
                let upload_subject = format_upload_subject(
                    &local_paths
                        .iter()
                        .map(|local_path| format_local_name(local_path))
                        .collect::<Vec<String>>(),
                );
                let pasted_text = pasted_text.clone();
                let classify_transfer_stop = Arc::clone(&transfer_stop);
                let spawn_result = std::thread::Builder::new()
                    .name("koshi-paste-classify".to_string())
                    .spawn(move || {
                        classify_pasted_paths(
                            upload_serial,
                            &pasted_text,
                            &local_paths,
                            should_compare_clipboard,
                            classify_deadline,
                            classify_transfer_stop.get_stop_flag(),
                            &incoming_sender,
                        );
                    });
                (upload_subject, spawn_result)
            }
            PasteSource::EmptyPaste { .. } | PasteSource::ClipboardImageAction { .. } => {
                let image_file_name = format_clipboard_image_file_name(SystemTime::now());
                let worker_image_file_name = image_file_name.clone();
                let spawn_result = std::thread::Builder::new()
                    .name("koshi-clipboard-image".to_string())
                    .spawn(move || {
                        read_clipboard_image(
                            upload_serial,
                            &worker_image_file_name,
                            classify_deadline,
                            &incoming_sender,
                        );
                    });
                (image_file_name, spawn_result)
            }
        };
        self.paste_upload.upload_flow = Some(UploadFlow {
            upload_serial,
            paste_source,
            upload_subject,
            upload_step: UploadStep::Classifying { classify_deadline },
            upload_inventory: None,
            upload_id: None,
            held_byte_count: 0,
            transfer_stop,
            input_hold: Some(InputHold::default()),
            typed_input_count: 0,
        });
        if let Err(spawn_error) = spawn_result {
            tracing::warn!(%spawn_error, "could not start the paste classify worker");
            self.end_flow_after_unknown_class(client, &spawn_error.to_string());
        }
    }

    /// End the flow over a clipboard image that could not be read, or a flow
    /// whose worker could not start, because of `error_detail`: the action
    /// posts the `Warning` `Could not read the clipboard image: <detail>`, and
    /// the paste goes up as it was
    /// ([`end_flow_with_unchanged_paste`](Self::end_flow_with_unchanged_paste)).
    fn end_flow_after_unknown_class(&mut self, client: &mut Client, error_detail: &str) {
        let is_image_action = matches!(
            self.paste_upload
                .upload_flow
                .as_ref()
                .map(|upload_flow| &upload_flow.paste_source),
            Some(PasteSource::ClipboardImageAction { .. })
        );
        if is_image_action {
            client.post_core_notification(
                NotificationSeverity::Warning,
                &format!(
                    "Could not read the clipboard image: {}.",
                    sanitize_reported_text(error_detail)
                ),
                NonZeroU32::MIN,
                SystemTime::now(),
            );
        }
        self.end_flow_with_unchanged_paste(client);
    }

    /// End the flow with no upload: take the card down, send the paste exactly
    /// as it was, an empty paste, or nothing for the action, then send the
    /// held input in order. With no link, the flow waits to paste until the
    /// next link ([`note_upload_link_restored`](Self::note_upload_link_restored)).
    /// Does nothing with no flow.
    fn end_flow_with_unchanged_paste(&mut self, client: &mut Client) {
        if !self.is_linked {
            self.wait_to_paste(client, FlowEnding::UnchangedPaste);
            return;
        }
        let Some(upload_flow) = self.paste_upload.upload_flow.take() else {
            return;
        };
        upload_flow.transfer_stop.stop();
        client.clear_prompt_card();
        self.paste_upload
            .finish_terminal_drop(&upload_flow.paste_source, DropOperation::Copied);
        if let Some(unchanged_paste_text) = upload_flow.paste_source.find_unchanged_paste_text() {
            self.send_pane_paste(
                client,
                unchanged_paste_text.to_string(),
                upload_flow
                    .paste_source
                    .get_painted_input_pane_moved_by_others_count(),
            );
        }
        self.release_input_hold(client, upload_flow.input_hold);
    }

    /// Keep the flow until the next link, which sends what `flow_ending` names:
    /// its workers stop, and the progress card waits for the link for remote
    /// paths. No card shows for the paste as it was. Does nothing with no flow.
    fn wait_to_paste(&mut self, client: &mut Client, flow_ending: FlowEnding) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        upload_flow.transfer_stop.stop();
        upload_flow.upload_step = UploadStep::WaitingToPaste { flow_ending };
        self.update_prompt_card(client);
    }

    /// Send every input `input_hold` held, oldest first
    /// ([`send_held_input`](Self::send_held_input)).
    fn release_input_hold(&mut self, client: &mut Client, input_hold: Option<InputHold>) {
        let Some(input_hold) = input_hold else {
            return;
        };
        for held_input in input_hold.held_inputs {
            self.send_held_input(client, held_input);
        }
    }

    /// Stop the flow: stop its workers, take the card down, drop the held
    /// input and put back the lock mode its first held lock command changed,
    /// and post one `Warning`. With `failure_detail`, the notice reads
    /// `Could not upload shot.png to desk: <detail>. Nothing was pasted.`; with
    /// `None`, `Stopped uploading shot.png. Nothing was pasted.`. Held input
    /// adds `, and the 12 keys typed after the paste were dropped` before the
    /// period. Does nothing with no flow.
    fn drop_upload_flow(&mut self, client: &mut Client, failure_detail: Option<&str>) {
        let Some(upload_flow) = self.paste_upload.upload_flow.take() else {
            return;
        };
        upload_flow.transfer_stop.stop();
        client.clear_prompt_card();
        self.paste_upload
            .finish_terminal_drop(&upload_flow.paste_source, DropOperation::Cancelled);
        if let Some(input_hold) = &upload_flow.input_hold {
            roll_back_held_lock_commands(client, &input_hold.held_inputs);
        }
        let notice_text = format_dropped_upload_notice(
            &upload_flow.upload_subject,
            self.get_session_place(),
            failure_detail,
            upload_flow.typed_input_count,
        );
        client.post_core_notification(
            NotificationSeverity::Warning,
            &notice_text,
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }

    /// Answer `core:upload-pasted-files` on the question card: start the upload
    /// once the count ended, and else mark it chosen, which starts it when the
    /// count ends. Does nothing while no question card shows.
    fn choose_upload(&mut self, client: &mut Client) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        let UploadStep::Asking { is_upload_chosen } = &mut upload_flow.upload_step else {
            return;
        };
        if upload_flow.upload_inventory.is_none() {
            *is_upload_chosen = true;
            self.update_prompt_card(client);
            return;
        }
        self.start_upload_attempt(client);
    }

    /// Answer one event a worker reported. An event of a flow that ended is
    /// dropped.
    ///
    /// - `Classified` while the flow classifies: text sends the paste as it
    ///   was. A drop asks with `ask-before-upload #true` and else starts the
    ///   upload. A clipboard that could not be read asks for a paste, and ends
    ///   a flow over a clipboard image as [`end_flow_after_unknown_class`](Self::end_flow_after_unknown_class)
    ///   states. For the action, text posts the `Info` `The clipboard holds no
    ///   image`. A text answer that comes once the question card asks sends
    ///   the paste as it was; every other late answer changes nothing.
    /// - `Counted`: a count that failed sends the paste as it was and posts the
    ///   `Warning` `Could not upload <subject>: <error>. The paste went up as
    ///   text.` An inventory starts the upload that waits for it.
    /// - `BytesHeld` and `TransferWaiting` update the progress card.
    /// - `AttemptEnded`: final paths paste
    ///   ([`paste_remote_paths`](Self::paste_remote_paths)). A lost transfer connection waits for a new link,
    ///   and with a link, tries again at once after an attempt that moved bytes
    ///   or that started under an earlier link ([`Uplink::link_serial`]), and
    ///   else fails the upload once the link timeout passes with the link
    ///   still up. A failure drops the flow.
    pub(super) fn handle_paste_upload_event(
        &mut self,
        client: &mut Client,
        paste_upload_event: PasteUploadEvent,
    ) {
        let upload_serial = match &paste_upload_event {
            PasteUploadEvent::Classified { upload_serial, .. }
            | PasteUploadEvent::Counted { upload_serial, .. }
            | PasteUploadEvent::BytesHeld { upload_serial, .. }
            | PasteUploadEvent::TransferWaiting { upload_serial, .. }
            | PasteUploadEvent::AttemptEnded { upload_serial, .. } => *upload_serial,
        };
        let Some(upload_flow) = self
            .paste_upload
            .upload_flow
            .as_mut()
            .filter(|upload_flow| upload_flow.upload_serial == upload_serial)
        else {
            return;
        };
        match paste_upload_event {
            PasteUploadEvent::Classified { paste_class, .. } => {
                self.apply_paste_class(client, paste_class);
            }
            PasteUploadEvent::Counted {
                inventory_result, ..
            } => match inventory_result {
                Ok(upload_inventory) => {
                    upload_flow.upload_inventory = Some(Arc::new(upload_inventory));
                    let is_upload_waiting = matches!(
                        upload_flow.upload_step,
                        UploadStep::Asking {
                            is_upload_chosen: true
                        } | UploadStep::Uploading {
                            upload_attempt: UploadAttempt::WaitingForCount
                        }
                    );
                    if is_upload_waiting {
                        self.start_upload_attempt(client);
                    } else {
                        self.update_prompt_card(client);
                    }
                }
                Err(inventory_error) => {
                    let notice_text = format!(
                        "Could not upload {}: {}. The paste went up as text.",
                        upload_flow.upload_subject,
                        sanitize_reported_text(&inventory_error.to_string())
                    );
                    client.post_core_notification(
                        NotificationSeverity::Warning,
                        &notice_text,
                        NonZeroU32::MIN,
                        SystemTime::now(),
                    );
                    self.end_flow_with_unchanged_paste(client);
                }
            },
            PasteUploadEvent::BytesHeld {
                held_byte_count, ..
            } => {
                upload_flow.held_byte_count = held_byte_count;
                if let UploadStep::Uploading {
                    upload_attempt:
                        UploadAttempt::Running {
                            running_transfer_count,
                            ..
                        },
                } = &mut upload_flow.upload_step
                {
                    *running_transfer_count = None;
                }
                self.update_prompt_card(client);
            }
            PasteUploadEvent::TransferWaiting {
                running_transfer_count: waiting_transfer_count,
                ..
            } => {
                if let UploadStep::Uploading {
                    upload_attempt:
                        UploadAttempt::Running {
                            running_transfer_count,
                            ..
                        },
                } = &mut upload_flow.upload_step
                {
                    *running_transfer_count = Some(waiting_transfer_count);
                }
                self.update_prompt_card(client);
            }
            PasteUploadEvent::AttemptEnded {
                link_serial,
                attempt_result,
                ..
            } => {
                self.apply_attempt_result(client, link_serial, attempt_result);
            }
        }
    }

    /// Apply the classify's answer `paste_class` to the flow, as
    /// [`handle_paste_upload_event`](Self::handle_paste_upload_event) states.
    fn apply_paste_class(&mut self, client: &mut Client, paste_class: PasteClass) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        let is_classifying = matches!(upload_flow.upload_step, UploadStep::Classifying { .. });
        if !is_classifying {
            if paste_class == PasteClass::Text
                && matches!(upload_flow.upload_step, UploadStep::Asking { .. })
            {
                self.end_flow_with_unchanged_paste(client);
            }
            return;
        }
        let is_image_source = !matches!(
            upload_flow.paste_source,
            PasteSource::Paste { .. } | PasteSource::TerminalDrop { .. }
        );
        match paste_class {
            PasteClass::Text => {
                if matches!(
                    upload_flow.paste_source,
                    PasteSource::ClipboardImageAction { .. }
                ) {
                    client.post_core_notification(
                        NotificationSeverity::Info,
                        "The clipboard holds no image. Copy an image, then try again.",
                        NonZeroU32::MIN,
                        SystemTime::now(),
                    );
                }
                self.end_flow_with_unchanged_paste(client);
            }
            PasteClass::Unknown { error_detail } if is_image_source => {
                self.end_flow_after_unknown_class(client, &error_detail);
            }
            PasteClass::Unknown { .. } => {
                upload_flow.upload_step = UploadStep::Asking {
                    is_upload_chosen: false,
                };
                self.update_prompt_card(client);
            }
            PasteClass::Drop => {
                upload_flow.upload_step = if client
                    .get_client_config()
                    .file_transfer
                    .should_ask_before_upload
                {
                    UploadStep::Asking {
                        is_upload_chosen: false,
                    }
                } else {
                    UploadStep::Uploading {
                        upload_attempt: UploadAttempt::WaitingForCount,
                    }
                };
                if upload_flow.upload_inventory.is_some()
                    && matches!(upload_flow.upload_step, UploadStep::Uploading { .. })
                {
                    self.start_upload_attempt(client);
                } else {
                    self.update_prompt_card(client);
                }
            }
        }
    }

    /// Apply the end of an attempt, `attempt_result`, to the flow, as
    /// [`handle_paste_upload_event`](Self::handle_paste_upload_event) states.
    fn apply_attempt_result(
        &mut self,
        client: &mut Client,
        attempt_link_serial: u64,
        attempt_result: Result<Vec<String>, UploadAttemptError>,
    ) {
        let is_linked = self.is_linked;
        let is_link_newer = attempt_link_serial != self.link_serial;
        let link_timeout = Duration::from_millis(u64::from(self.remote_link_timeout_ms));
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        let UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running { .. },
        } = upload_flow.upload_step
        else {
            return;
        };
        match attempt_result {
            Ok(remote_paths) => self.paste_remote_paths(client, remote_paths),
            Err(UploadAttemptError::Stopped) => {}
            Err(UploadAttemptError::Failed { error_detail }) => {
                self.drop_upload_flow(client, Some(&error_detail));
            }
            Err(UploadAttemptError::ConnectionLost {
                error_detail,
                has_moved_bytes,
            }) => {
                if is_linked && (has_moved_bytes || is_link_newer) {
                    self.start_upload_attempt(client);
                    return;
                }
                upload_flow.upload_step = UploadStep::Uploading {
                    upload_attempt: UploadAttempt::WaitingForLink {
                        give_up_at: is_linked.then(|| Instant::now() + link_timeout),
                        error_detail,
                    },
                };
                self.update_prompt_card(client);
            }
        }
    }

    /// Run the flow's deadlines that `current_time` reached: a classify still
    /// running asks for a paste, and ends a flow over a clipboard image with
    /// `the clipboard did not answer in 2 seconds`; a lost transfer connection
    /// whose link stayed up past the link timeout fails the upload with what
    /// ended it.
    pub(super) fn expire_paste_upload_timers(
        &mut self,
        client: &mut Client,
        current_time: Instant,
    ) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_ref() else {
            return;
        };
        match &upload_flow.upload_step {
            UploadStep::Classifying { classify_deadline } if *classify_deadline <= current_time => {
                self.apply_paste_class(
                    client,
                    PasteClass::Unknown {
                        error_detail: "the clipboard did not answer in 2 seconds".to_string(),
                    },
                );
            }
            UploadStep::Uploading {
                upload_attempt:
                    UploadAttempt::WaitingForLink {
                        give_up_at: Some(give_up_at),
                        error_detail,
                    },
            } if *give_up_at <= current_time => {
                let error_detail = error_detail.clone();
                self.drop_upload_flow(client, Some(&error_detail));
            }
            _ => {}
        }
    }

    /// Apply the end of the attachment's link to the session
    /// ([`Uplink::note_link_lost`]) to the flow: a lost transfer connection
    /// waits for the next link instead of a deadline.
    pub(super) fn note_upload_link_lost(&mut self, client: &mut Client) {
        if let Some(UploadFlow {
            upload_step:
                UploadStep::Uploading {
                    upload_attempt: UploadAttempt::WaitingForLink { give_up_at, .. },
                },
            ..
        }) = self.paste_upload.upload_flow.as_mut()
        {
            *give_up_at = None;
        }
        self.update_prompt_card(client);
    }

    /// Apply a new link to the session ([`Uplink::note_link_restored`]) to
    /// the flow: a flow that waits to paste pastes now, and an attempt that
    /// waits for the link starts again on the new ticket.
    pub(super) fn note_upload_link_restored(&mut self, client: &mut Client) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        match &upload_flow.upload_step {
            UploadStep::WaitingToPaste {
                flow_ending: FlowEnding::RemotePaths { remote_paths },
            } => {
                let remote_paths = remote_paths.clone();
                self.paste_remote_paths(client, remote_paths);
            }
            UploadStep::WaitingToPaste {
                flow_ending: FlowEnding::UnchangedPaste,
            } => self.end_flow_with_unchanged_paste(client),
            UploadStep::Uploading {
                upload_attempt: UploadAttempt::WaitingForLink { .. },
            } => self.start_upload_attempt(client),
            _ => self.update_prompt_card(client),
        }
    }

    /// Start an attempt of the counted upload: make the upload's id on the
    /// first attempt, then start the worker that sends the bytes
    /// ([`open_upload_connection`], [`send_upload_bytes`]) and show the progress card. With no link, the
    /// attempt waits for the next one. An id that cannot be made, a server that
    /// handed this attach no transfer ticket, and a worker that cannot start
    /// fail the upload. Does nothing before the count ends.
    fn start_upload_attempt(&mut self, client: &mut Client) {
        let is_linked = self.is_linked;
        let upload_destination = self.paste_upload.upload_destination.clone();
        let incoming_sender = self.paste_upload.incoming_sender.clone();
        let remote_link_timeout_ms = self.remote_link_timeout_ms;
        let Some(upload_flow) = self.paste_upload.upload_flow.as_mut() else {
            return;
        };
        let Some(upload_inventory) = upload_flow.upload_inventory.clone() else {
            return;
        };
        let upload_id = match upload_flow.upload_id {
            Some(upload_id) => upload_id,
            None => match TransferId::generate() {
                Ok(upload_id) => *upload_flow.upload_id.insert(upload_id),
                Err(random_error) => {
                    let failure_detail = format!("no upload id could be made: {random_error}");
                    self.drop_upload_flow(client, Some(&failure_detail));
                    return;
                }
            },
        };
        if !is_linked {
            upload_flow.upload_step = UploadStep::Uploading {
                upload_attempt: UploadAttempt::WaitingForLink {
                    give_up_at: None,
                    error_detail: "the link to the session ended".to_string(),
                },
            };
            self.update_prompt_card(client);
            return;
        }
        let Some(upload_destination) = upload_destination else {
            return;
        };
        let transfer_ticket = self.transfer_ticket.clone();
        if matches!(upload_destination, UploadDestination::Remote(_)) && transfer_ticket.is_none() {
            self.drop_upload_flow(
                client,
                Some("the server handed this attach no transfer ticket"),
            );
            return;
        }
        let upload_serial = upload_flow.upload_serial;
        let link_serial = self.link_serial;
        let transfer_stop = Arc::clone(&upload_flow.transfer_stop);
        let spawn_result = std::thread::Builder::new()
            .name("koshi-upload".to_string())
            .spawn(move || {
                let upload_link_timeout_ms = match upload_destination {
                    UploadDestination::Remote(_) => Some(remote_link_timeout_ms),
                    UploadDestination::OtherAccount { .. } => None,
                };
                let attempt_result = open_upload_connection(
                    &upload_destination,
                    transfer_ticket.as_ref(),
                    remote_link_timeout_ms,
                    &transfer_stop,
                    upload_serial,
                    &incoming_sender,
                )
                .and_then(|transfer_halves| {
                    send_upload_bytes(
                        transfer_halves,
                        upload_id,
                        &upload_inventory,
                        upload_link_timeout_ms,
                        &transfer_stop,
                        upload_serial,
                        &incoming_sender,
                    )
                });
                transfer_stop.clear_attempt_connection();
                let _ =
                    incoming_sender.send(Incoming::PasteUpload(PasteUploadEvent::AttemptEnded {
                        upload_serial,
                        link_serial,
                        attempt_result,
                    }));
            });
        if let Err(spawn_error) = spawn_result {
            let failure_detail = format!("the upload worker could not start: {spawn_error}");
            self.drop_upload_flow(client, Some(&failure_detail));
            return;
        }
        upload_flow.upload_step = UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: upload_flow.held_byte_count,
                running_transfer_count: None,
            },
        };
        self.update_prompt_card(client);
    }

    /// End the flow whose upload finished with `remote_paths`, the final path
    /// of each top-level entry: take the card down, then send the paste with
    /// each file word replaced by its remote path, under the move count of the
    /// original paste, then the held input in order. One `Info` notice names
    /// the path: `Uploaded shot.png (2.4 MB) to desk as `<path>`, or the
    /// folder that holds several entries.
    ///
    /// A frame painted since the paste with a higher move count pastes nothing,
    /// and posts the `Warning` `Nothing was pasted. Uploaded shot.png, but your
    /// view changed. The path is `<path>`.`. A path of a Windows session that
    /// holds `%`, `$` or `` ` `` ([`has_windows_shell_expanded_character`])
    /// pastes nothing, and posts the `Warning` `Nothing was pasted. Uploaded
    /// 50%off.txt, but a path holds characters a Windows shell expands. The path
    /// is `<path>`.`. A paste that is not sent drops the held input, puts back
    /// the lock mode its first held lock command changed, and names the dropped
    /// keys in the notice: `Nothing was pasted, and the 1 key typed after the
    /// paste was dropped. Uploaded …` ([`format_dropped_input_clause`]). A path count that
    /// differs from the upload's top-level entries fails the upload. With no
    /// link, the flow waits to paste until the next link.
    fn paste_remote_paths(&mut self, client: &mut Client, remote_paths: Vec<String>) {
        if !self.is_linked {
            self.wait_to_paste(client, FlowEnding::RemotePaths { remote_paths });
            return;
        }
        let Some(upload_flow) = self.paste_upload.upload_flow.as_ref() else {
            return;
        };
        let top_level_entry_count = upload_flow
            .upload_inventory
            .as_deref()
            .map_or(0, count_top_level_entries);
        if remote_paths.len() != top_level_entry_count || remote_paths.is_empty() {
            let failure_detail = format!(
                "the session named {} paths for {} uploaded entries",
                remote_paths.len(),
                top_level_entry_count
            );
            self.drop_upload_flow(client, Some(&failure_detail));
            return;
        }
        let Some(upload_flow) = self.paste_upload.upload_flow.take() else {
            return;
        };
        client.clear_prompt_card();
        self.paste_upload
            .finish_terminal_drop(&upload_flow.paste_source, DropOperation::Copied);
        let pasted_text = match &upload_flow.paste_source {
            PasteSource::Paste {
                pasted_text,
                pasted_paths,
                ..
            }
            | PasteSource::TerminalDrop {
                pasted_text,
                pasted_paths,
                ..
            } => rewrite_paste_with_remote_paths(
                pasted_text,
                pasted_paths,
                &remote_paths,
                OsFamily::get_own(),
                self.session_os_family,
            ),
            PasteSource::EmptyPaste { .. } | PasteSource::ClipboardImageAction { .. } => {
                format_quoted_path(&remote_paths[0], WordQuoting::Bare, self.session_os_family)
            }
        };
        let shown_remote_path = sanitize_reported_text(&resolve_shown_remote_path(
            &remote_paths,
            self.session_os_family,
        ));
        let painted_input_pane_moved_by_others_count = upload_flow
            .paste_source
            .get_painted_input_pane_moved_by_others_count();
        let is_view_changed = client
            .get_input_read_clock()
            .get_painted_input_pane_moved_by_others_count()
            > painted_input_pane_moved_by_others_count;
        let has_expanded_character = remote_paths.iter().any(|remote_path| {
            has_windows_shell_expanded_character(remote_path, self.session_os_family)
        });
        let refusal_reason = if is_view_changed {
            Some("your view changed")
        } else if has_expanded_character {
            Some("a path holds characters a Windows shell expands")
        } else {
            None
        };
        if let Some(refusal_reason) = refusal_reason {
            if let Some(input_hold) = &upload_flow.input_hold {
                roll_back_held_lock_commands(client, &input_hold.held_inputs);
            }
            client.post_core_notification(
                NotificationSeverity::Warning,
                &format!(
                    "Nothing was pasted{dropped_input_clause}. Uploaded {upload_subject}, but {refusal_reason}. The path is `{shown_remote_path}`.",
                    dropped_input_clause = format_dropped_input_clause(upload_flow.typed_input_count),
                    upload_subject = upload_flow.upload_subject,
                ),
                NonZeroU32::MIN,
                SystemTime::now(),
            );
            return;
        }
        self.send_pane_paste(
            client,
            pasted_text,
            painted_input_pane_moved_by_others_count,
        );
        let total_byte_count = upload_flow
            .upload_inventory
            .as_deref()
            .map_or(0, TransferInventory::get_total_byte_count);
        client.post_core_notification(
            NotificationSeverity::Info,
            &format!(
                "Uploaded {} ({}) to {} as `{shown_remote_path}`.",
                upload_flow.upload_subject,
                format_byte_count(total_byte_count),
                self.get_session_place()
            ),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
        self.release_input_hold(client, upload_flow.input_hold);
    }

    /// Show the card the flow's step asks for, with its text
    /// ([`format_question_card_text`], [`format_progress_card_text`]), or take
    /// the card down while the flow classifies or with no flow.
    fn update_prompt_card(&self, client: &mut Client) {
        let Some(upload_flow) = self.paste_upload.upload_flow.as_ref() else {
            client.clear_prompt_card();
            return;
        };
        let session_place = self.get_session_place();
        let upload_inventory = upload_flow.upload_inventory.as_deref();
        match &upload_flow.upload_step {
            UploadStep::Classifying { .. } => {
                client.clear_prompt_card();
            }
            UploadStep::Asking { is_upload_chosen } => {
                client.set_prompt_card(
                    PromptCardKind::FileUploadQuestion,
                    format_question_card_text(
                        &upload_flow.upload_subject,
                        session_place,
                        upload_inventory,
                        *is_upload_chosen,
                    ),
                );
            }
            UploadStep::Uploading { upload_attempt } => {
                let progress_note = match upload_attempt {
                    UploadAttempt::WaitingForCount => ProgressNote::Counting,
                    UploadAttempt::Running {
                        running_transfer_count: Some(running_transfer_count),
                        ..
                    } => ProgressNote::TransferWaiting {
                        running_transfer_count: *running_transfer_count,
                    },
                    UploadAttempt::Running {
                        attempt_started_at,
                        attempt_start_held_byte_count,
                        running_transfer_count: None,
                    } => {
                        let attempt_duration = attempt_started_at.elapsed();
                        ProgressNote::Rate {
                            byte_rate_per_second: (attempt_duration >= MIN_BYTE_RATE_DURATION)
                                .then(|| {
                                    let sent_byte_count = upload_flow
                                        .held_byte_count
                                        .saturating_sub(*attempt_start_held_byte_count);
                                    (sent_byte_count as f64 / attempt_duration.as_secs_f64()) as u64
                                }),
                            is_resumed: *attempt_start_held_byte_count > 0,
                        }
                    }
                    UploadAttempt::WaitingForLink { .. } => ProgressNote::WaitingForLink,
                };
                client.set_prompt_card(
                    PromptCardKind::FileUploadProgress,
                    format_progress_card_text(
                        &upload_flow.upload_subject,
                        session_place,
                        upload_flow.held_byte_count,
                        upload_inventory.map(TransferInventory::get_total_byte_count),
                        progress_note,
                    ),
                );
            }
            UploadStep::WaitingToPaste {
                flow_ending: FlowEnding::UnchangedPaste,
            } => {
                client.clear_prompt_card();
            }
            UploadStep::WaitingToPaste {
                flow_ending: FlowEnding::RemotePaths { .. },
            } => {
                let total_byte_count =
                    upload_inventory.map(TransferInventory::get_total_byte_count);
                client.set_prompt_card(
                    PromptCardKind::FileUploadProgress,
                    format_progress_card_text(
                        &upload_flow.upload_subject,
                        session_place,
                        total_byte_count.unwrap_or(0),
                        total_byte_count,
                        ProgressNote::WaitingForLink,
                    ),
                );
            }
        }
    }
}

/// What the progress card says after the percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressNote {
    /// The count has not ended: `counting…` in place of the percentage.
    Counting,
    /// The byte rate, or `None` before [`MIN_BYTE_RATE_DURATION`] passed.
    Rate {
        /// Bytes a second.
        byte_rate_per_second: Option<u64>,
        /// Whether the attempt started with bytes the server held from an
        /// attempt whose link dropped.
        is_resumed: bool,
    },
    /// The server holds the connection back: `waiting: 4 transfers from this
    /// token are running`.
    TransferWaiting {
        /// The transfers that run.
        running_transfer_count: u32,
    },
    /// The attempt waits for a link: `waiting for the link`.
    WaitingForLink,
}

/// Whether a request that pastes `pasted_text` is over
/// [`MAX_FRAME_BYTE_COUNT`]. JSON writes one byte of text as six bytes at most.
fn is_paste_over_frame_cap(pasted_text: &str) -> bool {
    /// The most bytes a paste request has besides its text.
    const MAX_PASTE_REQUEST_HEAD_BYTE_COUNT: usize = 1024;
    let text_byte_limit = MAX_FRAME_BYTE_COUNT as usize - MAX_PASTE_REQUEST_HEAD_BYTE_COUNT;
    if pasted_text.len() * 6 <= text_byte_limit {
        return false;
    }
    serde_json::to_string(pasted_text).is_ok_and(|wire_text| wire_text.len() > text_byte_limit)
}

/// How many keys, bindings and pastes `held_input` is: one per key of a
/// [`HeldInput::Keyboard`], and one for every other input.
fn count_held_inputs(held_input: &HeldInput) -> usize {
    match held_input {
        HeldInput::Keyboard { key_inputs, .. } => key_inputs.len(),
        HeldInput::FiredBinding { .. }
        | HeldInput::LockCommand { .. }
        | HeldInput::Paste { .. } => 1,
    }
}

/// The entries of `upload_inventory` whose path holds no `/`: one per dropped
/// file or folder.
fn count_top_level_entries(upload_inventory: &TransferInventory) -> usize {
    upload_inventory
        .list_transfer_entries()
        .iter()
        .filter(|transfer_entry| !transfer_entry.relative_path.contains('/'))
        .count()
}

/// The path a notice names for `remote_paths`, the paths of a session on
/// `session_os_family`: the one path, or the folder that holds the first of
/// several, cut at its last separator of that system.
/// `["/u/s/a.png", "/u/s/b.png"]` on POSIX gives `/u/s`.
fn resolve_shown_remote_path(remote_paths: &[String], session_os_family: OsFamily) -> String {
    let [first_remote_path, other_remote_paths @ ..] = remote_paths else {
        return String::new();
    };
    if other_remote_paths.is_empty() {
        return first_remote_path.clone();
    }
    let separators: &[char] = match session_os_family {
        OsFamily::Posix => &['/'],
        OsFamily::Windows => &['\\', '/'],
    };
    match first_remote_path.rfind(separators) {
        Some(separator_index) => first_remote_path[..separator_index].to_string(),
        None => first_remote_path.clone(),
    }
}

/// The last component of `local_path` as a card shows it, filtered by
/// [`sanitize_reported_text`]. A path with no last component shows whole.
fn format_local_name(local_path: &Path) -> String {
    let local_name = match local_path.file_name() {
        Some(file_name) => file_name.to_string_lossy(),
        None => local_path.to_string_lossy(),
    };
    sanitize_reported_text(&local_name)
}

/// What the card and the notices call an upload of `top_level_names`: the one
/// name, or the first name and how many more. `["shot.png"]` gives `shot.png`,
/// and `["shot.png", "a.log", "b.log"]` gives `shot.png and 2 more`.
fn format_upload_subject(top_level_names: &[String]) -> String {
    match top_level_names {
        [] => String::new(),
        [only_name] => only_name.clone(),
        [first_name, other_names @ ..] => format!("{first_name} and {} more", other_names.len()),
    }
}

/// The file name of the clipboard image read at `read_at`:
/// `clipboard-20261127T100000Z.png`.
fn format_clipboard_image_file_name(read_at: SystemTime) -> String {
    format!("clipboard-{}.png", format_utc_basic_stamp(read_at))
}

/// The question card's text for `upload_subject` going to `session_place`:
///
/// - before the count: `Upload My Docs (counting…) to desk?`, and `Upload My
///   Docs (counting, uploads when counted) to desk?` once the person chose to
///   upload;
/// - files only: `Upload shot.png (2.4 MB) to desk and paste its path there?`,
///   `their paths there` for several;
/// - with a folder: `Upload My Docs (34 files, 12.1 MB, 2 links or special
///   files skipped) to desk?`, the skipped part only when something was
///   skipped.
fn format_question_card_text(
    upload_subject: &str,
    session_place: &str,
    upload_inventory: Option<&TransferInventory>,
    is_upload_chosen: bool,
) -> String {
    let Some(upload_inventory) = upload_inventory else {
        let count_note = if is_upload_chosen {
            "counting, uploads when counted"
        } else {
            "counting…"
        };
        return format!("Upload {upload_subject} ({count_note}) to {session_place}?");
    };
    let transfer_entries = upload_inventory.list_transfer_entries();
    let total_size_text = format_byte_count(upload_inventory.get_total_byte_count());
    let has_folder = transfer_entries
        .iter()
        .any(|transfer_entry| transfer_entry.entry_kind == TransferEntryKind::Folder);
    if !has_folder {
        let path_words = if transfer_entries.len() == 1 {
            "its path"
        } else {
            "their paths"
        };
        return format!(
            "Upload {upload_subject} ({total_size_text}) to {session_place} and paste \
             {path_words} there?"
        );
    }
    let file_count = transfer_entries
        .iter()
        .filter(|transfer_entry| transfer_entry.entry_kind == TransferEntryKind::File)
        .count();
    let file_count_text = if file_count == 1 {
        "1 file".to_string()
    } else {
        format!("{file_count} files")
    };
    let skipped_text = match upload_inventory.get_skipped_entry_count() {
        0 => String::new(),
        1 => ", 1 link or special file skipped".to_string(),
        skipped_entry_count => format!(", {skipped_entry_count} links or special files skipped"),
    };
    format!(
        "Upload {upload_subject} ({file_count_text}, {total_size_text}{skipped_text}) to \
         {session_place}?"
    )
}

/// The progress card's text for `upload_subject` going to `session_place`, with
/// `held_byte_count` of `total_byte_count` bytes held:
/// `Uploading shot.png to desk · 45% · 2.1 MB/s · 12s left`. The percentage
/// is rounded down, and an upload of no bytes reads `100%`. `progress_note`
/// adds `· 2.1 MB/s · 12s left` ([`format_time_left`]), with no time left at
/// a rate of `0`; before the rate is known, `· resumed after link drop` for
/// an attempt that resumed and nothing otherwise;
/// `· waiting: 4 transfers from this token are running`; or
/// `· waiting for the link`. `Counting` reads `Uploading My Docs to desk ·
/// counting…`.
fn format_progress_card_text(
    upload_subject: &str,
    session_place: &str,
    held_byte_count: u64,
    total_byte_count: Option<u64>,
    progress_note: ProgressNote,
) -> String {
    let card_head = format!("Uploading {upload_subject} to {session_place}");
    let Some(total_byte_count) = total_byte_count else {
        return format!("{card_head} · counting…");
    };
    if progress_note == ProgressNote::Counting {
        return format!("{card_head} · counting…");
    }
    let held_percent = if total_byte_count == 0 {
        100
    } else {
        u128::from(held_byte_count.min(total_byte_count)) * 100 / u128::from(total_byte_count)
    };
    match progress_note {
        ProgressNote::Rate {
            byte_rate_per_second: Some(0),
            ..
        } => format!("{card_head} · {held_percent}% · 0 B/s"),
        ProgressNote::Rate {
            byte_rate_per_second: Some(byte_rate_per_second),
            ..
        } => {
            let left_byte_count = total_byte_count.saturating_sub(held_byte_count);
            format!(
                "{card_head} · {held_percent}% · {}/s · {} left",
                format_byte_count(byte_rate_per_second),
                format_time_left(left_byte_count.div_ceil(byte_rate_per_second))
            )
        }
        ProgressNote::Rate {
            byte_rate_per_second: None,
            is_resumed: true,
        } => format!("{card_head} · {held_percent}% · resumed after link drop"),
        ProgressNote::TransferWaiting {
            running_transfer_count,
        } => format!(
            "{card_head} · {held_percent}% · waiting: {running_transfer_count} transfers from \
             this token are running"
        ),
        ProgressNote::WaitingForLink => {
            format!("{card_head} · {held_percent}% · waiting for the link")
        }
        ProgressNote::Rate {
            byte_rate_per_second: None,
            is_resumed: false,
        }
        | ProgressNote::Counting => format!("{card_head} · {held_percent}%"),
    }
}

/// `left_second_count` as a card shows the time that is left: `12s`
/// under a minute, `3m 5s` under an hour, and `1h 2m` from an hour on.
pub(super) fn format_time_left(left_second_count: u64) -> String {
    let left_minute_count = left_second_count / 60;
    if left_minute_count == 0 {
        return format!("{left_second_count}s");
    }
    let left_hour_count = left_minute_count / 60;
    if left_hour_count == 0 {
        return format!("{left_minute_count}m {}s", left_second_count % 60);
    }
    format!("{left_hour_count}h {}m", left_minute_count % 60)
}

/// The notice of a flow that ends with nothing pasted, for `upload_subject`
/// going to `session_place`: `Could not upload shot.png to desk: <detail>.` for
/// a failure, and `Stopped uploading shot.png.` for a stop, then ` Nothing was
/// pasted`, then for `typed_input_count` above zero
/// `, and the 12 keys typed after the paste were dropped`, or
/// `, and the 1 key typed after the paste was dropped`, and a period.
fn format_dropped_upload_notice(
    upload_subject: &str,
    session_place: &str,
    failure_detail: Option<&str>,
    typed_input_count: usize,
) -> String {
    let notice_head = match failure_detail {
        Some(failure_detail) => format!(
            "Could not upload {upload_subject} to {session_place}: {}.",
            sanitize_reported_text(failure_detail)
        ),
        None => format!("Stopped uploading {upload_subject}."),
    };
    format!(
        "{notice_head} Nothing was pasted{}.",
        format_dropped_input_clause(typed_input_count)
    )
}

/// The clause that names the input dropped after a paste that was not sent:
/// empty for `typed_input_count` `0`, `, and the 1 key typed after the paste
/// was dropped` for `1`, and `, and the 12 keys typed after the paste were
/// dropped` for `12`.
fn format_dropped_input_clause(typed_input_count: usize) -> String {
    match typed_input_count {
        0 => String::new(),
        1 => ", and the 1 key typed after the paste was dropped".to_string(),
        _ => format!(", and the {typed_input_count} keys typed after the paste were dropped"),
    }
}

/// Classify the paste `pasted_text`, whose words name `local_paths`, by
/// `classify_deadline`, and report on `incoming_sender` under `upload_serial`:
///
/// 1. A path that is no file or folder once links are followed reports
///    [`PasteClass::Text`].
/// 2. With `should_compare_clipboard`, the clipboard text read by
///    `classify_deadline`: a text equal to the paste
///    ([`is_paste_the_clipboard_text`]) reports `Text`, another text `Drop`, and
///    a read that fails `Unknown`. Without it, the paths report `Drop`.
/// 3. After `Drop` or `Unknown`, the count ([`build_transfer_inventory`]) reports
///    `Counted`. The count stops at the next entry once `should_stop` is set.
fn classify_pasted_paths(
    upload_serial: u64,
    pasted_text: &str,
    local_paths: &[PathBuf],
    should_compare_clipboard: bool,
    classify_deadline: Instant,
    should_stop: &AtomicBool,
    incoming_sender: &mpsc::SyncSender<Incoming>,
) {
    let report_paste_class = |paste_class: PasteClass| {
        let _ = incoming_sender.send(Incoming::PasteUpload(PasteUploadEvent::Classified {
            upload_serial,
            paste_class,
        }));
    };
    let is_every_path_file_or_folder = local_paths.iter().all(|local_path| {
        std::fs::metadata(local_path)
            .is_ok_and(|path_metadata| path_metadata.is_file() || path_metadata.is_dir())
    });
    if !is_every_path_file_or_folder {
        report_paste_class(PasteClass::Text);
        return;
    }
    let paste_class = if !should_compare_clipboard {
        PasteClass::Drop
    } else {
        match read_clipboard_text(classify_deadline) {
            Ok(clipboard_text) if is_paste_the_clipboard_text(pasted_text, &clipboard_text) => {
                PasteClass::Text
            }
            Ok(_) => PasteClass::Drop,
            Err(read_error) => PasteClass::Unknown {
                error_detail: read_error.to_string(),
            },
        }
    };
    let is_text = paste_class == PasteClass::Text;
    report_paste_class(paste_class);
    if is_text {
        return;
    }
    let _ = incoming_sender.send(Incoming::PasteUpload(PasteUploadEvent::Counted {
        upload_serial,
        inventory_result: build_transfer_inventory(
            local_paths,
            should_stop,
            &WorkProgress::default(),
        ),
    }));
}

/// Read this machine's clipboard image by `read_deadline`, and report on
/// `incoming_sender` under `upload_serial`: an image reports [`PasteClass::Drop`],
/// then `Counted` with an inventory of one file named `image_file_name`
/// ([`build_held_bytes_inventory`]); no image reports `Text`; a read that
/// fails reports `Unknown`.
fn read_clipboard_image(
    upload_serial: u64,
    image_file_name: &str,
    read_deadline: Instant,
    incoming_sender: &mpsc::SyncSender<Incoming>,
) {
    let (paste_class, png_bytes) = match read_clipboard_png(read_deadline) {
        Ok(Some(png_bytes)) => (PasteClass::Drop, Some(png_bytes)),
        Ok(None) => (PasteClass::Text, None),
        Err(read_error) => (
            PasteClass::Unknown {
                error_detail: read_error.to_string(),
            },
            None,
        ),
    };
    let _ = incoming_sender.send(Incoming::PasteUpload(PasteUploadEvent::Classified {
        upload_serial,
        paste_class,
    }));
    let Some(png_bytes) = png_bytes else {
        return;
    };
    let _ = incoming_sender.send(Incoming::PasteUpload(PasteUploadEvent::Counted {
        upload_serial,
        inventory_result: build_held_bytes_inventory(image_file_name, png_bytes),
    }));
}

/// Open a transfer connection to `upload_destination`. A session on a server
/// gets `transfer_ticket`, and every wait the server names is reported on
/// `incoming_sender` under `upload_serial`. A remote connection's reads and
/// writes end after `remote_link_timeout_ms` of silence. `transfer_stop` keeps
/// a handle on the connection: a remote connection's socket, or both
/// directions of a local connection. A stop ends both directions.
///
/// # Errors
/// [`UploadAttemptError::ConnectionLost`] for a connection that could not be
/// opened, and [`UploadAttemptError::Failed`] for a refusal and for a server
/// session with no `transfer_ticket`.
fn open_upload_connection(
    upload_destination: &UploadDestination,
    transfer_ticket: Option<&ConnectionToken>,
    remote_link_timeout_ms: u32,
    transfer_stop: &TransferStop,
    upload_serial: u64,
    incoming_sender: &mpsc::SyncSender<Incoming>,
) -> Result<(FrameReader, FrameWriter), UploadAttemptError> {
    let transfer_halves = match upload_destination {
        UploadDestination::Remote(remote_session) => {
            let Some(transfer_ticket) = transfer_ticket else {
                return Err(UploadAttemptError::Failed {
                    error_detail: "the server handed this attach no transfer ticket".to_string(),
                });
            };
            open_ticket_transfer_connection(
                &remote_session.saved_server_handle,
                &SessionSelector::SessionId(remote_session.session_id),
                transfer_ticket,
                Duration::from_millis(u64::from(remote_link_timeout_ms)),
                Some(transfer_stop),
                |running_transfer_count| {
                    let _ = incoming_sender.send(Incoming::PasteUpload(
                        PasteUploadEvent::TransferWaiting {
                            upload_serial,
                            running_transfer_count,
                        },
                    ));
                },
            )
            .map_err(classify_dial_error)?
        }
        UploadDestination::OtherAccount {
            runtime_directory,
            shared_sessions_base_directory,
            session_id,
            owner_user_id,
        } => open_other_account_transfer_connection(
            runtime_directory,
            shared_sessions_base_directory.as_deref(),
            *session_id,
            *owner_user_id,
            transfer_stop,
        )?,
    };
    Ok(transfer_halves)
}

/// Send every byte of the upload `upload_id` of `upload_inventory` that the
/// session does not hold, on the connection [`open_upload_connection`] opened,
/// with [`send_upload`] under `transfer_stop`, naming `link_timeout_ms` in the
/// `OpenUpload`. The bytes the session holds
/// are reported on `incoming_sender` under `upload_serial` at most once every
/// [`UPLOAD_PROGRESS_REPORT_INTERVAL_DURATION`], and once all of them are held.
///
/// # Errors
/// [`UploadAttemptError::ConnectionLost`] for a connection that ended,
/// [`UploadAttemptError::Stopped`] once the stop flag of `transfer_stop` is
/// set, and [`UploadAttemptError::Failed`] for every other end.
fn send_upload_bytes(
    (mut frame_reader, frame_writer): (FrameReader, FrameWriter),
    upload_id: TransferId,
    upload_inventory: &TransferInventory,
    link_timeout_ms: Option<u32>,
    transfer_stop: &TransferStop,
    upload_serial: u64,
    incoming_sender: &mpsc::SyncSender<Incoming>,
) -> Result<Vec<String>, UploadAttemptError> {
    let mut last_report_at: Option<Instant> = None;
    let mut attempt_progress = AttemptProgress::default();
    let send_result = send_upload(
        &mut frame_reader,
        frame_writer,
        upload_id,
        upload_inventory,
        link_timeout_ms,
        transfer_stop,
        |held_byte_count| {
            attempt_progress.record_held_byte_count(held_byte_count);
            let current_time = Instant::now();
            let is_report_due = last_report_at.is_none_or(|last_report_at| {
                current_time.duration_since(last_report_at)
                    >= UPLOAD_PROGRESS_REPORT_INTERVAL_DURATION
            }) || held_byte_count == upload_inventory.get_total_byte_count();
            if !is_report_due {
                return;
            }
            last_report_at = Some(current_time);
            let _ = incoming_sender.send(Incoming::PasteUpload(PasteUploadEvent::BytesHeld {
                upload_serial,
                held_byte_count,
            }));
        },
    );
    send_result
        .map_err(|send_error| classify_send_error(send_error, attempt_progress.has_moved_bytes()))
}

/// Open a transfer connection to the session `session_id` that the account
/// `owner_user_id` runs, through its socket and endpoint token, and send the
/// Hello. `transfer_stop` keeps the handle on both directions of the
/// connection from before the Hello
/// ([`TransferStop::register_attempt_connection_closer`]). A session that replaces its process image meanwhile is reached
/// through its new endpoint ([`ipc_client::run_session_exchange_across_restart`]).
///
/// # Errors
/// [`UploadAttemptError::ConnectionLost`] when the session cannot be reached,
/// and [`UploadAttemptError::Failed`] when it refuses the Hello or is not
/// running.
fn open_other_account_transfer_connection(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    session_id: SessionId,
    owner_user_id: u32,
    transfer_stop: &TransferStop,
) -> Result<(FrameReader, FrameWriter), UploadAttemptError> {
    ipc_client::run_session_exchange_across_restart(
        runtime_directory,
        shared_sessions_base_directory,
        session_id,
        Some(owner_user_id),
        None,
        |endpoint| {
            let build_unavailable =
                |ipc_error: koshi_ipc::error::IpcError| CliError::IpcUnavailable {
                    detail: ipc_error.to_string(),
                };
            let session_connection = ipc_client::connect_to_session(endpoint, session_id, None)?;
            transfer_stop.register_attempt_connection_closer(
                session_connection
                    .create_connection_closer()
                    .map_err(build_unavailable)?,
            );
            let (mut frame_reader, mut frame_writer) = session_connection.split();
            let hello_response = ipc_client::exchange_session_hello(
                &mut frame_reader,
                &mut frame_writer,
                &endpoint.connection_token,
            )
            .map_err(build_unavailable)?;
            talk::parse_session_hello_answer(hello_response)?;
            Ok((frame_reader, frame_writer))
        },
    )
    .map_err(|session_error| match session_error {
        CliError::IpcUnavailable { .. } | CliError::SessionAnswerTimedOut => {
            UploadAttemptError::ConnectionLost {
                error_detail: session_error.to_string(),
                has_moved_bytes: false,
            }
        }
        session_error => UploadAttemptError::Failed {
            error_detail: session_error.to_string(),
        },
    })
}

/// The attempt error of `dial_error`: a path that failed and a restarting
/// server lose the connection; a refusal fails the upload.
fn classify_dial_error(dial_error: DialError) -> UploadAttemptError {
    match dial_error {
        DialError::Unreachable(dial_failure) | DialError::Restarting(dial_failure) => {
            UploadAttemptError::ConnectionLost {
                error_detail: dial_failure.to_string(),
                has_moved_bytes: false,
            }
        }
        DialError::Refused(refusal) => UploadAttemptError::Failed {
            error_detail: refusal.to_string(),
        },
    }
}

/// The attempt error of `send_error`: an ended connection loses it, carrying
/// `has_moved_bytes`, a stop stops, and every other end fails the upload.
fn classify_send_error(send_error: UploadSendError, has_moved_bytes: bool) -> UploadAttemptError {
    match send_error {
        UploadSendError::Sending(TransferSendError::LinkEnded { error_detail }) => {
            UploadAttemptError::ConnectionLost {
                error_detail,
                has_moved_bytes,
            }
        }
        UploadSendError::Sending(TransferSendError::Stopped) => UploadAttemptError::Stopped,
        send_error => UploadAttemptError::Failed {
            error_detail: send_error.to_string(),
        },
    }
}
