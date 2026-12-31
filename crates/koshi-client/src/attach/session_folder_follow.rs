//! The session folder of the server this terminal is attached to, as this
//! terminal shows it.
//!
//! 1. An attachment to a server with a grant for the whole machine starts one
//!    thread, on Linux and macOS.
//! 2. When the state folder of the server holds an edit that the server does
//!    not have, the thread asks the router to open the session folder.
//! 3. The thread follows the folder on a connection to the router
//!    ([`follow_session_folder`]). The router counts one attached terminal per
//!    follow. Each change reaches the attach loop as
//!    [`Incoming::SessionFolder`].
//! 4. A follow that the router ends starts again at once. When that one gives
//!    no change, the thread waits until the router's endpoint file changes.
//! 5. An edit that waits for a person posts one question. The question goes
//!    when the edit goes, or its path, state or bytes change, also when another
//!    terminal answered it. An answer names the bytes that its question was
//!    about, and the router refuses it for any other bytes.
//! 6. A question that finds no place among the other questions of the terminal
//!    posts one `Warning`, and is asked once a place is free.
//! 7. One entry says where the files stand: the server is not reachable, edits
//!    wait for it, or it saved them. Each such post takes the place of the one
//!    before it. Saves that follow each other within
//!    [`SAVE_BURST_GAP_DURATION`] are counted together, and the first one alone
//!    raises a toast. Example: a `git commit` that writes 12 files shows `12
//!    files → desk · saved`.
//! 8. An answer goes to the router on a connection of its own. An answer that
//!    fails posts a `Warning`, and the question comes back.
//! 9. Two or more saved files that wait for the answer whether to send them
//!    have one question: `30 saved files are not on desk yet.`, with `Send all`
//!    and `Look at each`. Its count follows the edits that wait. `Send all`
//!    sends each file at the version its edit started from. `Look at each` asks
//!    about each file on its own card. A deletion always has its own card.
//!
//! Example: `report.pdf` changed on `desk` while this terminal had no
//! connection. The question reads `desk's report.pdf changed since you opened
//! it. Yours can replace it, or be saved as report (laptop).pdf`, with
//! `Overwrite desk`, `Discard mine` and `Save mine as report (laptop).pdf`.

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::byte_count::format_byte_count;
use koshi_core::client::ClientOrigin;
use koshi_core::notification::{NotificationId, NotificationSeverity, WaitingEditQuestion};
use koshi_core::text::{format_counted_noun, sanitize_reported_text};
use koshi_ipc::router::{resolve_router_endpoint_path, RouterRequestKind, RouterResult};
use koshi_ipc::session_folder::{
    has_stored_edits, resolve_session_folder_state_path, HiddenNames, SentWaitingEdit,
    SessionFolderChange, SessionFolderEvent, ShownEdit, WaitingEdit, WaitingEditAnswer,
    WaitingEditOutcome, WaitingEditState,
};
use koshi_ipc::transport::ConnectionCloser;
use koshi_link::config_watch::{ConfigFileWatch, WatchedConfigFiles};
use koshi_link::ipc_client;
use koshi_link::remote_client::SavedServerHandle;
use koshi_link::router_client::{follow_session_folder, submit_router_request};
use koshi_link::talk::ROUTER_PEER_WORDS;
use koshi_renderer::notification::WaitingEditChoice;

use super::{Home, Incoming, Uplink};
use crate::Client;

#[cfg(test)]
mod tests;

/// The longest time between two saves of one [`SaveBurst`]: 10 seconds.
const SAVE_BURST_GAP_DURATION: Duration = Duration::from_secs(10);

/// The most files a [`SaveBurst`] counts.
const MAX_COUNTED_SAVED_FILE_COUNT: usize = 1000;

/// The saves that follow each other within [`SAVE_BURST_GAP_DURATION`].
#[derive(Default)]
struct SaveBurst {
    /// When the server last saved a file. `None` before the first save.
    last_saved_at: Option<Instant>,
    /// The path of each saved file, up to [`MAX_COUNTED_SAVED_FILE_COUNT`].
    saved_paths: HashSet<Vec<String>>,
}

impl SaveBurst {
    /// Count the save of the file `path_names` at `saved_at`. Returns whether
    /// it starts a new burst, which counts from this save.
    fn note_save(&mut self, path_names: &[String], saved_at: Instant) -> bool {
        let is_new_burst = self.last_saved_at.is_none_or(|last_saved_at| {
            saved_at.saturating_duration_since(last_saved_at) > SAVE_BURST_GAP_DURATION
        });
        if is_new_burst {
            self.saved_paths.clear();
        }
        self.last_saved_at = Some(saved_at);
        if self.saved_paths.len() < MAX_COUNTED_SAVED_FILE_COUNT {
            self.saved_paths.insert(path_names.to_vec());
        }
        is_new_burst
    }

    /// The burst as its entry shows it after the save of the file `path_names`:
    /// `report.pdf → desk · saved` for one file, `12 files → desk · saved` for
    /// more, and `1000+ files → desk · saved` from
    /// [`MAX_COUNTED_SAVED_FILE_COUNT`] on.
    fn format_text(&self, path_names: &[String], server_reference: &str) -> String {
        let saved_text = match self.saved_paths.len() {
            0 | 1 => format_edit_file_name(path_names).to_string(),
            MAX_COUNTED_SAVED_FILE_COUNT => format!("{MAX_COUNTED_SAVED_FILE_COUNT}+ files"),
            saved_file_count => format!("{saved_file_count} files"),
        };
        format!("{saved_text} → {server_reference} · saved.")
    }
}

/// What a thread of the session folder reports to the attach loop.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SessionFolderReport {
    /// The router sent a change of the folder.
    FolderChanged {
        /// The server as the follow named it, such as `desk`.
        server_reference: String,
        /// The change.
        session_folder_change: SessionFolderChange,
    },
    /// The folder holds an edit that the server does not have, and did not
    /// open.
    StoredEditsNotOpened {
        /// The server, such as `desk`.
        server_reference: String,
        /// Why the folder did not open.
        failure_text: String,
    },
    /// The router answered an answer to a waiting edit, or the ask failed.
    AnswerEnded {
        /// The edit as this terminal knew it when the person answered.
        waiting_edit: WaitingEdit,
        /// What the answer did, or why it did not apply.
        answer_result: Result<WaitingEditOutcome, String>,
    },
    /// The router answered `Send all`, or the ask failed.
    SendAllEnded {
        /// The entry number of each edit that was asked to be sent.
        sent_entry_numbers: Vec<u64>,
        /// Why the edits were not sent.
        send_result: Result<(), String>,
    },
}

/// The session folder of one attachment. Dropping it ends its follow thread
/// and does not wait for it.
pub(super) struct SessionFolderFollow {
    /// Names the server for each ask.
    saved_server_handle: SavedServerHandle,
    /// The folder that holds the router's endpoint file.
    runtime_directory: PathBuf,
    /// The attach loop's channel.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// Every waiting edit after the last change.
    waiting_edit_by_entry_number: BTreeMap<u64, WaitingEdit>,
    /// Each waiting edit that this terminal posted a question or a notice
    /// about, as the post showed it, by entry number.
    posted_edit_by_entry_number: BTreeMap<u64, WaitingEdit>,
    /// Each edit that the question about every saved file counts, by entry
    /// number.
    summarized_edit_by_entry_number: BTreeMap<u64, WaitingEdit>,
    /// Whether the person answered `Look at each`, until no saved file waits
    /// for an answer.
    is_looking_at_each: bool,
    /// Whether the question about every saved file found no place when it was
    /// last posted.
    is_summary_unasked: bool,
    /// Each question that found no place, with its text, by the entry number of
    /// its edit.
    unasked_question_by_entry_number: BTreeMap<u64, (String, WaitingEditQuestion)>,
    /// The revision of the notification history at which a question last found
    /// no place. No question finds one until the revision changes.
    full_notification_revision: Option<u64>,
    /// What the last change said about the server.
    is_server_reachable: bool,
    /// The entry that says where the files stand, and its text. `None` before the
    /// first one.
    folder_notice: Option<(NotificationId, String)>,
    /// The saves that the entry counts.
    save_burst: SaveBurst,
    /// The router connection of the follow thread.
    router_connection_slot: Arc<RouterConnectionSlot>,
    /// Wakes the follow thread. `None` for a follow with no thread, which only
    /// a test builds.
    _endpoint_file_watch: Option<ConfigFileWatch>,
}

impl Drop for SessionFolderFollow {
    fn drop(&mut self) {
        self.router_connection_slot.end();
    }
}

/// The handle on the open router connection of a follow thread, shared with
/// the attach loop.
#[derive(Default)]
struct RouterConnectionSlot {
    slot_state: Mutex<RouterConnectionSlotState>,
}

#[derive(Default)]
struct RouterConnectionSlotState {
    /// Whether the attachment ended.
    is_ended: bool,
    /// Closes the open connection, or `None` while none is open.
    connection_closer: Option<ConnectionCloser>,
}

impl RouterConnectionSlot {
    fn lock_state(&self) -> MutexGuard<'_, RouterConnectionSlotState> {
        self.slot_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold `connection_closer` in the place of an earlier one. Returns
    /// `false`, and holds nothing, once the slot ended.
    fn set_connection_closer(&self, connection_closer: ConnectionCloser) -> bool {
        let mut slot_state = self.lock_state();
        if slot_state.is_ended {
            return false;
        }
        slot_state.connection_closer = Some(connection_closer);
        true
    }

    /// Let go of the connection. Returns whether the slot goes on.
    fn clear_connection_closer(&self) -> bool {
        let mut slot_state = self.lock_state();
        slot_state.connection_closer = None;
        !slot_state.is_ended
    }

    /// Close the open connection, and take no other one.
    fn end(&self) {
        let mut slot_state = self.lock_state();
        slot_state.is_ended = true;
        if let Some(connection_closer) = slot_state.connection_closer.take() {
            connection_closer.close();
        }
    }
}

/// The router's endpoint file. Each reading wakes the follow thread. At most
/// one wake-up waits.
struct WatchedRouterEndpointFile {
    endpoint_file_path: PathBuf,
    endpoint_change_sender: mpsc::SyncSender<()>,
}

impl WatchedRouterEndpointFile {
    /// The endpoint file in `runtime_directory`, and the receiver of its
    /// wake-ups.
    fn from_runtime_directory(runtime_directory: &Path) -> (Self, mpsc::Receiver<()>) {
        let (endpoint_change_sender, endpoint_change_receiver) = mpsc::sync_channel(1);
        let watched_endpoint_file = WatchedRouterEndpointFile {
            endpoint_file_path: resolve_router_endpoint_path(runtime_directory),
            endpoint_change_sender,
        };
        (watched_endpoint_file, endpoint_change_receiver)
    }
}

impl WatchedConfigFiles for WatchedRouterEndpointFile {
    fn list_watched_file_paths(&self) -> Vec<PathBuf> {
        vec![self.endpoint_file_path.clone()]
    }

    fn reload_config_files(&mut self, watch_failure_texts: Vec<String>) -> bool {
        for watch_failure_text in &watch_failure_texts {
            tracing::warn!("the session folder follow: {watch_failure_text}");
        }
        !matches!(
            self.endpoint_change_sender.try_send(()),
            Err(TrySendError::Disconnected(()))
        )
    }
}

/// Start the follow of the session folder of `home`'s server. `None` when one
/// of these holds:
///
/// - `home` is this machine;
/// - `client_origin`, the session's record of this client, says the client's
///   secret does not open the whole machine;
/// - this machine mounts no session folder, as on Windows;
/// - this machine has no runtime directory, or a thread does not start. Both go
///   to the log at warn level.
pub(super) fn start_session_folder_follow(
    home: &Home,
    client_origin: ClientOrigin,
    incoming_sender: &mpsc::SyncSender<Incoming>,
) -> Option<SessionFolderFollow> {
    let can_mount_session_folder = cfg!(any(target_os = "linux", target_os = "macos"));
    if !can_mount_session_folder || !client_origin.has_whole_machine_grant() {
        return None;
    }
    let Home::Remote {
        saved_server_handle,
    } = home
    else {
        return None;
    };
    let runtime_directory = match ipc_client::resolve_runtime_directory() {
        Ok(runtime_directory) => runtime_directory,
        Err(runtime_directory_error) => {
            tracing::warn!(%runtime_directory_error, "this terminal does not follow the session folder");
            return None;
        }
    };
    match SessionFolderFollow::start(
        saved_server_handle.clone(),
        runtime_directory,
        koshi_paths::resolve_data_directory(),
        incoming_sender.clone(),
    ) {
        Ok(session_folder_follow) => Some(session_folder_follow),
        Err(spawn_error) => {
            tracing::warn!(%spawn_error, "this terminal does not follow the session folder");
            None
        }
    }
}

impl SessionFolderFollow {
    /// A follow with no thread, of a folder with no waiting edit.
    fn without_thread(
        saved_server_handle: SavedServerHandle,
        runtime_directory: PathBuf,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Self {
        SessionFolderFollow {
            saved_server_handle,
            runtime_directory,
            incoming_sender,
            waiting_edit_by_entry_number: BTreeMap::new(),
            posted_edit_by_entry_number: BTreeMap::new(),
            summarized_edit_by_entry_number: BTreeMap::new(),
            is_looking_at_each: false,
            is_summary_unasked: false,
            unasked_question_by_entry_number: BTreeMap::new(),
            full_notification_revision: None,
            is_server_reachable: true,
            folder_notice: None,
            save_burst: SaveBurst::default(),
            router_connection_slot: Arc::default(),
            _endpoint_file_watch: None,
        }
    }

    /// Start the follow thread `koshi-session-folder-follow` and the watch on
    /// the router's endpoint file in `runtime_directory`. Stored edits are
    /// looked up under `data_directory`.
    ///
    /// # Errors
    /// The error of a thread that could not be started.
    fn start(
        saved_server_handle: SavedServerHandle,
        runtime_directory: PathBuf,
        data_directory: Option<PathBuf>,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> std::io::Result<Self> {
        let mut session_folder_follow = SessionFolderFollow::without_thread(
            saved_server_handle,
            runtime_directory,
            incoming_sender,
        );
        let (watched_endpoint_file, endpoint_change_receiver) =
            WatchedRouterEndpointFile::from_runtime_directory(
                &session_folder_follow.runtime_directory,
            );
        let follow_worker = FollowWorker {
            saved_server_handle: session_folder_follow.saved_server_handle.clone(),
            runtime_directory: session_folder_follow.runtime_directory.clone(),
            data_directory,
            incoming_sender: session_folder_follow.incoming_sender.clone(),
            router_connection_slot: Arc::clone(&session_folder_follow.router_connection_slot),
        };
        thread::Builder::new()
            .name("koshi-session-folder-follow".to_string())
            .spawn(move || follow_worker.run(&endpoint_change_receiver))?;
        session_folder_follow._endpoint_file_watch =
            Some(ConfigFileWatch::start(watched_endpoint_file)?);
        Ok(session_folder_follow)
    }

    /// Show `session_folder_change` of the folder of `server_reference`:
    ///
    /// - remove the question of each edit that no longer waits, or whose path,
    ///   state or bytes changed;
    /// - post one question for each edit that waits for a person;
    /// - while the server is not reachable, show in one entry how many edits
    ///   wait for it, or that it is not reachable when no edit waits;
    /// - post what the change says happened. A save shows in that same entry.
    fn apply_folder_change(
        &mut self,
        client: &mut Client,
        server_reference: &str,
        session_folder_change: SessionFolderChange,
    ) {
        let SessionFolderChange {
            mount_path,
            waiting_edits_change,
            is_server_reachable,
            folder_event,
        } = session_folder_change;
        waiting_edits_change.apply_to(&mut self.waiting_edit_by_entry_number);
        self.posted_edit_by_entry_number
            .retain(|entry_number, posted_edit| {
                let is_unchanged = self
                    .waiting_edit_by_entry_number
                    .get(entry_number)
                    .is_some_and(|waiting_edit| is_posted_edit_current(posted_edit, waiting_edit));
                if !is_unchanged {
                    client.remove_waiting_edit_notification(*entry_number);
                    self.unasked_question_by_entry_number.remove(entry_number);
                }
                is_unchanged
            });
        self.summarized_edit_by_entry_number
            .retain(|entry_number, summarized_edit| {
                self.waiting_edit_by_entry_number
                    .get(entry_number)
                    .is_some_and(|waiting_edit| {
                        is_posted_edit_current(summarized_edit, waiting_edit)
                    })
            });
        let is_any_edit_told_waiting = self
            .posted_edit_by_entry_number
            .values()
            .any(|posted_edit| posted_edit.edit_state == WaitingEditState::WaitingToSend);
        let newest_untold_path_names =
            self.ask_about_waiting_edits(client, server_reference, is_server_reachable);
        let is_connection_lost = self.is_server_reachable && !is_server_reachable;
        self.is_server_reachable = is_server_reachable;
        let unsent_edits: Vec<&WaitingEdit> = self
            .waiting_edit_by_entry_number
            .values()
            .filter(|waiting_edit| waiting_edit.edit_state == WaitingEditState::WaitingToSend)
            .collect();
        let waiting_edit_count = unsent_edits.len();
        let told_path_names = newest_untold_path_names.or_else(|| {
            unsent_edits
                .first()
                .filter(|_| is_connection_lost)
                .map(|unsent_edit| unsent_edit.path_names.clone())
        });
        if let Some(path_names) = told_path_names {
            let waiting_text = match waiting_edit_count {
                1 => format!(
                    "An edit of {} waits for {server_reference}.",
                    format_edit_file_name(&path_names)
                ),
                _ => format!("{waiting_edit_count} edits wait for {server_reference}."),
            };
            self.post_folder_notice(client, &waiting_text, !is_any_edit_told_waiting);
        }
        if let (true, true, Some(mount_path)) = (
            is_connection_lost,
            self.waiting_edit_by_entry_number.is_empty(),
            mount_path,
        ) {
            self.post_folder_notice(
                client,
                &format!(
                    "{server_reference} is not reachable. The files you read before still open in `{}`.",
                    mount_path.display()
                ),
                true,
            );
        }
        match folder_event {
            Some(SessionFolderEvent::EditSaved { path_names }) => {
                let is_new_burst = self.save_burst.note_save(&path_names, Instant::now());
                let saved_text = self.save_burst.format_text(&path_names, server_reference);
                self.post_folder_notice(client, &saved_text, is_new_burst);
            }
            Some(SessionFolderEvent::DeletionRefused {
                path_names,
                reason_text,
            }) => post_warning(
                client,
                &format!(
                    "{server_reference} kept {}, which you deleted: {reason_text}.",
                    format_edit_file_name(&path_names)
                ),
            ),
            Some(SessionFolderEvent::NamesHidden { hidden_names }) => post_warning(
                client,
                &format_hidden_names_text(server_reference, &hidden_names),
            ),
            Some(SessionFolderEvent::GrantEnded { waiting_edit_count }) => post_warning(
                client,
                &format_grant_ended_text(server_reference, waiting_edit_count),
            ),
            None => {}
        }
    }

    /// Post one question for each edit that waits for a person and has none,
    /// lowest entry number first. Two or more saved files that wait for the
    /// answer whether to send them have one question together, unless the
    /// person answered `Look at each`.
    ///
    /// Returns the path of the newest edit that waits for a server that is not
    /// reachable and that no call named before.
    fn ask_about_waiting_edits(
        &mut self,
        client: &mut Client,
        server_reference: &str,
        is_server_reachable: bool,
    ) -> Option<Vec<String>> {
        self.summarize_saved_files(client, server_reference);
        let unposted_edits: Vec<WaitingEdit> = self
            .waiting_edit_by_entry_number
            .values()
            .filter(|waiting_edit| {
                let entry_number = waiting_edit.entry_number;
                !self.posted_edit_by_entry_number.contains_key(&entry_number)
                    && !self
                        .summarized_edit_by_entry_number
                        .contains_key(&entry_number)
            })
            .cloned()
            .collect();
        let mut newest_untold_path_names = None;
        for waiting_edit in unposted_edits {
            let entry_number = waiting_edit.entry_number;
            let is_posted = match build_waiting_edit_question(&waiting_edit, server_reference) {
                Some((question_text, waiting_edit_question)) => {
                    self.post_question(client, entry_number, question_text, waiting_edit_question);
                    true
                }
                None if !is_server_reachable => {
                    newest_untold_path_names = Some(waiting_edit.path_names.clone());
                    true
                }
                None => false,
            };
            if is_posted {
                self.posted_edit_by_entry_number
                    .insert(entry_number, waiting_edit);
            }
        }
        // The cards of the files stand before the question about all of them
        // goes, so the center keeps a question.
        if self.summarized_edit_by_entry_number.is_empty() {
            client.remove_waiting_summary_notification();
        }
        newest_untold_path_names
    }

    /// Put each saved file that waits for an answer into the question about all
    /// of them, when two or more wait and the person did not answer
    /// `Look at each`. Otherwise that question counts no file.
    fn summarize_saved_files(&mut self, client: &mut Client, server_reference: &str) {
        let saved_edits: Vec<WaitingEdit> = self
            .waiting_edit_by_entry_number
            .values()
            .filter(|waiting_edit| waiting_edit.edit_state == WaitingEditState::NeedsChoice)
            .cloned()
            .collect();
        if saved_edits.is_empty() {
            self.is_looking_at_each = false;
        }
        // An edit that was posted, with no card and no place to wait for, is
        // answered.
        let unanswered_edits: Vec<WaitingEdit> = saved_edits
            .into_iter()
            .filter(|saved_edit| {
                let entry_number = saved_edit.entry_number;
                !self.posted_edit_by_entry_number.contains_key(&entry_number)
                    || client.has_waiting_edit_notification(entry_number)
                    || self
                        .unasked_question_by_entry_number
                        .contains_key(&entry_number)
            })
            .collect();
        if self.is_looking_at_each || unanswered_edits.len() < 2 {
            self.summarized_edit_by_entry_number.clear();
            return;
        }
        let summary_text = format!(
            "{} saved files are not on {server_reference} yet.",
            unanswered_edits.len()
        );
        for unanswered_edit in unanswered_edits {
            let entry_number = unanswered_edit.entry_number;
            self.posted_edit_by_entry_number.remove(&entry_number);
            self.unasked_question_by_entry_number.remove(&entry_number);
            client.remove_waiting_edit_notification(entry_number);
            self.summarized_edit_by_entry_number
                .insert(entry_number, unanswered_edit);
        }
        let posted_at = SystemTime::now();
        let is_asked = client.post_waiting_summary_notification(&summary_text, posted_at);
        if !is_asked && !self.is_summary_unasked {
            client.post_unasked_question(summary_text.trim_end_matches('.'), posted_at);
        }
        self.is_summary_unasked = !is_asked;
        if !is_asked {
            self.full_notification_revision =
                Some(client.get_notification_history().get_revision());
        }
    }

    /// Ask the router to send every file that the question about all of them
    /// counts, on a thread that reports [`SessionFolderReport::SendAllEnded`].
    fn send_all(&mut self, client: &mut Client) {
        let summarized_edits = std::mem::take(&mut self.summarized_edit_by_entry_number);
        let sent_edits: Vec<SentWaitingEdit> = summarized_edits
            .values()
            .map(|summarized_edit| SentWaitingEdit {
                entry_number: summarized_edit.entry_number,
                edit_revision: summarized_edit.edit_revision,
            })
            .collect();
        let sent_entry_numbers: Vec<u64> = summarized_edits.keys().copied().collect();
        self.posted_edit_by_entry_number.extend(summarized_edits);
        let saved_server_handle = self.saved_server_handle.clone();
        let runtime_directory = self.runtime_directory.clone();
        let incoming_sender = self.incoming_sender.clone();
        let reported_entry_numbers = sent_entry_numbers.clone();
        let spawn_result = thread::Builder::new()
            .name("koshi-waiting-edit-answer".to_string())
            .spawn(move || {
                let send_request_kind = RouterRequestKind::SendWaitingEdits {
                    server_reference: saved_server_handle.refresh_server_reference(),
                    sent_edits,
                };
                let send_result = submit_answer(&runtime_directory, send_request_kind).map(|_| ());
                let _ = incoming_sender.send(Incoming::SessionFolder(Box::new(
                    SessionFolderReport::SendAllEnded {
                        sent_entry_numbers: reported_entry_numbers,
                        send_result,
                    },
                )));
            });
        if let Err(spawn_error) = spawn_result {
            self.apply_ended_send_all(client, &sent_entry_numbers, Err(spawn_error.to_string()));
        }
    }

    /// Show the end of `Send all`. After a failure, the files that were asked
    /// to be sent and still wait are asked about again.
    fn apply_ended_send_all(
        &mut self,
        client: &mut Client,
        sent_entry_numbers: &[u64],
        send_result: Result<(), String>,
    ) {
        let Err(failure_text) = send_result else {
            return;
        };
        post_warning(client, &failure_text);
        for entry_number in sent_entry_numbers {
            self.posted_edit_by_entry_number.remove(entry_number);
        }
        let server_reference = self.saved_server_handle.refresh_server_reference();
        self.ask_about_waiting_edits(client, &server_reference, true);
    }

    /// Post `text` as the entry that says where the files stand, in the place of
    /// the one before it. With `should_raise_toast`, a toast shows it. Without
    /// it, a `text` that the entry already has posts nothing.
    ///
    /// Example: a burst saves `a.txt` twice, and the entry reads
    /// `a.txt → desk · saved` with no `×2`.
    fn post_folder_notice(&mut self, client: &mut Client, text: &str, should_raise_toast: bool) {
        let replaced_notification_id = match &self.folder_notice {
            Some((_, shown_text)) if !should_raise_toast && shown_text == text => return,
            Some((notification_id, _)) => Some(*notification_id),
            None => None,
        };
        let notification_id = client.post_replacing_core_notification(
            replaced_notification_id,
            text,
            should_raise_toast,
            SystemTime::now(),
        );
        self.folder_notice = Some((notification_id, text.to_string()));
    }

    /// Show the end of an answer to `waiting_edit`. The question comes back
    /// after an answer that failed and after `Show`, while the edit waits.
    fn apply_ended_answer(
        &mut self,
        client: &mut Client,
        waiting_edit: &WaitingEdit,
        answer_result: Result<WaitingEditOutcome, String>,
    ) {
        let should_ask_again = match answer_result {
            Ok(WaitingEditOutcome::Applied) => false,
            Ok(WaitingEditOutcome::AnsweredElsewhere) => {
                post_info(
                    client,
                    &format!(
                        "Another terminal answered the question about {}.",
                        format_edit_file_name(&waiting_edit.path_names)
                    ),
                );
                true
            }
            Ok(WaitingEditOutcome::KeptOnViewer { kept_path }) => {
                post_info(
                    client,
                    &format!(
                        "{} is kept at `{}`.",
                        format_edit_file_name(&waiting_edit.path_names),
                        kept_path.display()
                    ),
                );
                false
            }
            Ok(WaitingEditOutcome::Shown(shown_edit)) => {
                post_info(client, &format_shown_edit_text(&shown_edit));
                true
            }
            Err(failure_text) => {
                post_warning(
                    client,
                    &format!(
                        "{}: {failure_text}",
                        format_edit_file_name(&waiting_edit.path_names)
                    ),
                );
                true
            }
        };
        if should_ask_again {
            self.ask_again(client, waiting_edit.entry_number);
        }
    }

    /// Post the question about the waiting edit `entry_number` again, in the
    /// place of the one that shows. Does nothing for an edit that no longer
    /// waits for a person.
    fn ask_again(&mut self, client: &mut Client, entry_number: u64) {
        let server_reference = self.saved_server_handle.refresh_server_reference();
        let waiting_question = self
            .waiting_edit_by_entry_number
            .get(&entry_number)
            .and_then(|waiting_edit| build_waiting_edit_question(waiting_edit, &server_reference));
        if let Some((question_text, waiting_edit_question)) = waiting_question {
            self.post_question(client, entry_number, question_text, waiting_edit_question);
        }
    }

    /// Post `waiting_edit_question` with `question_text` about the waiting edit
    /// `entry_number`. A question that finds no place posts a `Warning`, and
    /// waits for [`post_unasked_questions`](Self::post_unasked_questions).
    fn post_question(
        &mut self,
        client: &mut Client,
        entry_number: u64,
        question_text: String,
        waiting_edit_question: WaitingEditQuestion,
    ) {
        let posted_at = SystemTime::now();
        let is_asked = client.post_waiting_edit_notification(
            &question_text,
            entry_number,
            waiting_edit_question.clone(),
            posted_at,
        );
        if !is_asked {
            client.post_unasked_question(&question_text, posted_at);
            self.unasked_question_by_entry_number
                .insert(entry_number, (question_text, waiting_edit_question));
        }
    }

    /// Post each question that found no place, lowest entry number first, up to
    /// the first one that finds none again. Does nothing while the notification
    /// history is as it was when a question last found no place.
    fn post_unasked_questions(&mut self, client: &mut Client) {
        let notification_revision = client.get_notification_history().get_revision();
        if self.full_notification_revision == Some(notification_revision) {
            return;
        }
        if self.is_summary_unasked {
            let server_reference = self.saved_server_handle.refresh_server_reference();
            self.ask_about_waiting_edits(client, &server_reference, true);
        }
        while let Some(unasked_question) = self.unasked_question_by_entry_number.first_entry() {
            let (question_text, waiting_edit_question) = unasked_question.get();
            let is_asked = client.post_waiting_edit_notification(
                question_text,
                *unasked_question.key(),
                waiting_edit_question.clone(),
                SystemTime::now(),
            );
            if !is_asked {
                self.full_notification_revision =
                    Some(client.get_notification_history().get_revision());
                return;
            }
            unasked_question.remove();
        }
    }

    /// Send `waiting_edit_choice` for the waiting edit `entry_number` to the
    /// router, on a thread that reports [`SessionFolderReport::AnswerEnded`].
    /// `Leave`, and an edit that no longer waits, send nothing.
    fn send_answer(
        &mut self,
        client: &mut Client,
        entry_number: u64,
        waiting_edit_choice: WaitingEditChoice,
    ) {
        let Some(waiting_edit) = self
            .waiting_edit_by_entry_number
            .get(&entry_number)
            .cloned()
        else {
            return;
        };
        let waiting_edit_answer = match waiting_edit_choice {
            WaitingEditChoice::Send => WaitingEditAnswer::Send,
            WaitingEditChoice::Discard | WaitingEditChoice::KeepFile => WaitingEditAnswer::Discard,
            WaitingEditChoice::Show => WaitingEditAnswer::Show,
            WaitingEditChoice::Overwrite => WaitingEditAnswer::Overwrite,
            WaitingEditChoice::SaveCopy => WaitingEditAnswer::SaveCopy,
            WaitingEditChoice::CreateAgain => WaitingEditAnswer::CreateAgain,
            WaitingEditChoice::KeepOnViewer => {
                let Some(download_directory) = client.find_download_directory() else {
                    let failure_text =
                        "This machine has no download folder. Set download-folder in koshi.kdl."
                            .to_string();
                    self.apply_ended_answer(client, &waiting_edit, Err(failure_text));
                    return;
                };
                WaitingEditAnswer::KeepOnViewer { download_directory }
            }
            WaitingEditChoice::Leave => return,
        };
        let answered_edit = waiting_edit.clone();
        let saved_server_handle = self.saved_server_handle.clone();
        let runtime_directory = self.runtime_directory.clone();
        let incoming_sender = self.incoming_sender.clone();
        let spawn_result = thread::Builder::new()
            .name("koshi-waiting-edit-answer".to_string())
            .spawn(move || {
                let answer_request_kind = RouterRequestKind::AnswerWaitingEdit {
                    server_reference: saved_server_handle.refresh_server_reference(),
                    entry_number,
                    edit_revision: answered_edit.edit_revision,
                    path_names: answered_edit.path_names.clone(),
                    waiting_edit_answer,
                };
                let answer_result = submit_answer(&runtime_directory, answer_request_kind);
                let _ = incoming_sender.send(Incoming::SessionFolder(Box::new(
                    SessionFolderReport::AnswerEnded {
                        waiting_edit: answered_edit,
                        answer_result,
                    },
                )));
            });
        if let Err(spawn_error) = spawn_result {
            self.apply_ended_answer(client, &waiting_edit, Err(spawn_error.to_string()));
        }
    }
}

impl Uplink {
    /// Show `session_folder_report` on `client`. The answers that `client` gave
    /// before it go to the router first, each for the edit its question showed.
    pub(super) fn handle_session_folder_report(
        &mut self,
        client: &mut Client,
        session_folder_report: SessionFolderReport,
    ) {
        self.send_waiting_edit_answers(client);
        let Some(session_folder_follow) = &mut self.session_folder_follow else {
            return;
        };
        match session_folder_report {
            SessionFolderReport::FolderChanged {
                server_reference,
                session_folder_change,
            } => session_folder_follow.apply_folder_change(
                client,
                &server_reference,
                session_folder_change,
            ),
            SessionFolderReport::StoredEditsNotOpened {
                server_reference,
                failure_text,
            } => post_warning(
                client,
                &format!(
                    "{server_reference} does not have all your edits, and its folder did not open: {failure_text}. They wait in the session folder's outbox."
                ),
            ),
            SessionFolderReport::AnswerEnded {
                waiting_edit,
                answer_result,
            } => session_folder_follow.apply_ended_answer(client, &waiting_edit, answer_result),
            SessionFolderReport::SendAllEnded {
                sent_entry_numbers,
                send_result,
            } => {
                session_folder_follow.apply_ended_send_all(client, &sent_entry_numbers, send_result)
            }
        }
    }

    /// Send each answer to a waiting edit that `client` gave since the last
    /// call. Then ask each question that found no place before, while there is
    /// one.
    pub(super) fn apply_waiting_edit_answers(&mut self, client: &mut Client) {
        self.send_waiting_edit_answers(client);
        if let Some(session_folder_follow) = &mut self.session_folder_follow {
            session_folder_follow.post_unasked_questions(client);
        }
    }

    /// Send each answer to a waiting edit that `client` gave since the last
    /// call.
    fn send_waiting_edit_answers(&mut self, client: &mut Client) {
        let Some(session_folder_follow) = &mut self.session_folder_follow else {
            return;
        };
        for (entry_number, waiting_edit_choice) in client.take_waiting_edit_answers() {
            session_folder_follow.send_answer(client, entry_number, waiting_edit_choice);
        }
        match client.take_waiting_summary_answer() {
            Some(true) => session_folder_follow.send_all(client),
            Some(false) => {
                session_folder_follow.is_looking_at_each = true;
                let server_reference = session_folder_follow
                    .saved_server_handle
                    .refresh_server_reference();
                session_folder_follow.ask_about_waiting_edits(client, &server_reference, true);
            }
            None => {}
        }
    }
}

/// What the follow thread works with.
struct FollowWorker {
    saved_server_handle: SavedServerHandle,
    runtime_directory: PathBuf,
    data_directory: Option<PathBuf>,
    incoming_sender: mpsc::SyncSender<Incoming>,
    router_connection_slot: Arc<RouterConnectionSlot>,
}

impl FollowWorker {
    /// The body of the follow thread, as the [module documentation](self)
    /// states. Each wake-up of `endpoint_change_receiver` starts a follow.
    /// Returns once its sender is gone.
    fn run(&self, endpoint_change_receiver: &mpsc::Receiver<()>) {
        self.open_folder_with_stored_edits();
        while endpoint_change_receiver.recv().is_ok() {
            while self.follow_until_connection_ends() {}
        }
    }

    /// Ask the router to open the session folder when its state folder holds an
    /// edit that the server does not have. Starts a router when none runs. A
    /// folder that does not open is reported.
    fn open_folder_with_stored_edits(&self) {
        let Some(data_directory) = &self.data_directory else {
            return;
        };
        let Ok(saved_server) = self.saved_server_handle.refresh_saved_server() else {
            return;
        };
        let Some(certificate_fingerprint) = &saved_server.certificate_fingerprint else {
            return;
        };
        let state_folder_path =
            resolve_session_folder_state_path(data_directory, certificate_fingerprint);
        if !has_stored_edits(&state_folder_path) {
            return;
        }
        let server_reference = saved_server.get_server_reference().to_string();
        let open_result = submit_router_request(
            &self.runtime_directory,
            RouterRequestKind::OpenSessionFolder {
                server_reference: server_reference.clone(),
            },
        );
        let failure_text = match open_result {
            Ok(RouterResult::SessionFolderOpened { .. }) => return,
            Ok(RouterResult::Error(refusal)) => refusal.message,
            Ok(unexpected_result) => ROUTER_PEER_WORDS
                .build_unexpected_reply_error(&unexpected_result)
                .to_string(),
            Err(router_error) => router_error.to_string(),
        };
        self.send_report(SessionFolderReport::StoredEditsNotOpened {
            server_reference,
            failure_text,
        });
    }

    /// Follow the folder until the connection ends. Returns whether to follow
    /// it again at once: this follow gave a change, and the attachment goes on.
    fn follow_until_connection_ends(&self) -> bool {
        let Ok(saved_server) = self.saved_server_handle.refresh_saved_server() else {
            return false;
        };
        let server_reference = saved_server.get_server_reference();
        let mut has_taken_change = false;
        let follow_result = follow_session_folder(
            &self.runtime_directory,
            server_reference,
            |connection_closer| {
                self.router_connection_slot
                    .set_connection_closer(connection_closer)
            },
            |session_folder_change| {
                has_taken_change = true;
                self.send_report(SessionFolderReport::FolderChanged {
                    server_reference: server_reference.to_string(),
                    session_folder_change,
                })
            },
        );
        let is_attached = self.router_connection_slot.clear_connection_closer();
        if let Err(follow_error) = follow_result {
            tracing::debug!(%follow_error, "a session folder follow ended");
        }
        has_taken_change && is_attached
    }

    /// Hand `session_folder_report` to the attach loop. Returns whether the
    /// loop took it.
    fn send_report(&self, session_folder_report: SessionFolderReport) -> bool {
        self.incoming_sender
            .send(Incoming::SessionFolder(Box::new(session_folder_report)))
            .is_ok()
    }
}

/// Whether the question or the notice that was posted for `posted_edit` still
/// holds for `waiting_edit`, the same outbox entry now. A question holds for one
/// revision of the edit. A notice holds for each one.
fn is_posted_edit_current(posted_edit: &WaitingEdit, waiting_edit: &WaitingEdit) -> bool {
    posted_edit.path_names == waiting_edit.path_names
        && posted_edit.edit_state == waiting_edit.edit_state
        && (posted_edit.edit_revision == waiting_edit.edit_revision
            || waiting_edit.edit_state == WaitingEditState::WaitingToSend)
}

/// Send `answer_request_kind` to the router of `runtime_directory`, and give
/// what the answer did, or why it did not apply.
fn submit_answer(
    runtime_directory: &Path,
    answer_request_kind: RouterRequestKind,
) -> Result<WaitingEditOutcome, String> {
    match submit_router_request(runtime_directory, answer_request_kind) {
        Ok(RouterResult::WaitingEditAnswered(waiting_edit_outcome)) => Ok(waiting_edit_outcome),
        Ok(RouterResult::Error(refusal)) => Err(refusal.message),
        Ok(unexpected_result) => Err(ROUTER_PEER_WORDS
            .build_unexpected_reply_error(&unexpected_result)
            .to_string()),
        Err(router_error) => Err(router_error.to_string()),
    }
}

/// The question about `waiting_edit` of the folder of `server_reference`, with
/// its text. `None` for an edit that waits for the server.
fn build_waiting_edit_question(
    waiting_edit: &WaitingEdit,
    server_reference: &str,
) -> Option<(String, WaitingEditQuestion)> {
    let file_name = format_edit_file_name(&waiting_edit.path_names);
    match &waiting_edit.edit_state {
        WaitingEditState::WaitingToSend => None,
        WaitingEditState::NeedsChoice => Some((
            format!(
                "{file_name} has an edit that {server_reference} does not have. Send it, discard it, or show it first."
            ),
            WaitingEditQuestion::SendEdit,
        )),
        WaitingEditState::DeletionNeedsChoice => Some((
            format!(
                "{file_name} is deleted on this machine, and {server_reference} still has it. Keep the file, or send the deletion."
            ),
            WaitingEditQuestion::SendDeletion,
        )),
        WaitingEditState::ChangedOnServer { copy_file_name } => Some((
            format!(
                "{server_reference}'s {file_name} changed since you opened it. Yours can be saved as {copy_file_name}, or replace it."
            ),
            WaitingEditQuestion::ReplaceChangedFile {
                server_reference: sanitize_reported_text(server_reference),
                copy_file_name: sanitize_reported_text(copy_file_name),
            },
        )),
        WaitingEditState::GoneFromServer => Some((
            format!(
                "{server_reference}'s {file_name} is gone. Yours can create it again, or be kept on this machine."
            ),
            WaitingEditQuestion::RestoreDeletedFile,
        )),
        WaitingEditState::Refused {
            reason_text,
            can_send_again,
        } => {
            let refusal_text = format!(
                "{server_reference} could not save {file_name}: {reason_text}. Your edit waits in \
                 the session folder's outbox"
            );
            Some(if *can_send_again {
                (
                    format!("{refusal_text}. Send it again, discard it, or show it first."),
                    WaitingEditQuestion::SendEdit,
                )
            } else {
                (
                    format!(
                        "{refusal_text}. Keep it on this machine, discard it, or show it first."
                    ),
                    WaitingEditQuestion::KeepRefusedEdit,
                )
            })
        }
        WaitingEditState::Unreadable { reason_text } => Some((
            format!(
                "The edit of {file_name} that waits for {server_reference} does not read: {reason_text}. Keep it in the session folder's outbox, or discard it."
            ),
            WaitingEditQuestion::KeepUnreadableEdit,
        )),
    }
}

/// The name of the file at `path_names`, such as `report.pdf`, or `a file` for
/// an empty path.
fn format_edit_file_name(path_names: &[String]) -> &str {
    path_names.last().map_or("a file", String::as_str)
}

/// The details of `shown_edit`: `docs/report.pdf: 2.4 MB with your edit;
/// changed: 4.1 KB from byte 0, 512 B from byte 1200000, and 3 more parts`. An
/// edit with no changed part reads `docs/report.pdf: 0 B with your edit. Only
/// the length changed.`.
fn format_shown_edit_text(shown_edit: &ShownEdit) -> String {
    let length_text = format!(
        "{}: {} with your edit",
        shown_edit.path_names.join("/"),
        format_byte_count(shown_edit.file_length_bytes)
    );
    if shown_edit.first_written_ranges.is_empty() {
        return format!("{length_text}. Only the length changed.");
    }
    let mut changed_parts: Vec<String> = shown_edit
        .first_written_ranges
        .iter()
        .map(|written_range| {
            format!(
                "{} from byte {}",
                format_byte_count(written_range.byte_count),
                written_range.start_offset_byte_count
            )
        })
        .collect();
    let unlisted_part_count = shown_edit
        .written_range_count
        .saturating_sub(changed_parts.len());
    match unlisted_part_count {
        0 => {}
        1 => changed_parts.push("and 1 more part".to_string()),
        _ => changed_parts.push(format!("and {unlisted_part_count} more parts")),
    }
    format!("{length_text}. Changed: {}.", changed_parts.join(", "))
}

/// The entries of one folder that this machine cannot show: `desk's
/// /home/user/proj holds 5 names that this machine cannot show: a\.b, c\d, e\f
/// and 2 more`.
fn format_hidden_names_text(server_reference: &str, hidden_names: &HiddenNames) -> String {
    let unlisted_name_count = hidden_names
        .hidden_name_count
        .saturating_sub(hidden_names.first_hidden_names.len());
    let unlisted_text = match unlisted_name_count {
        0 => String::new(),
        _ => format!(" and {unlisted_name_count} more"),
    };
    format!(
        "{server_reference}'s {} holds {} that this machine cannot show: {}{unlisted_text}.",
        hidden_names.folder_path,
        format_counted_noun(hidden_names.hidden_name_count, "name", "names"),
        hidden_names.first_hidden_names.join(", "),
    )
}

/// What the end of the grant means for `waiting_edit_count` edits.
fn format_grant_ended_text(server_reference: &str, waiting_edit_count: usize) -> String {
    let edit_text = match waiting_edit_count {
        0 => "Its files no longer show here.".to_string(),
        1 => format!(
            "Your edit waits in the session folder's outbox. To save a copy, run `koshi folder \
             {server_reference} --keep <folder>`."
        ),
        _ => format!(
            "Your {waiting_edit_count} edits wait in the session folder's outbox. To save copies, \
             run `koshi folder {server_reference} --keep <folder>`."
        ),
    };
    format!("{server_reference} no longer accepts this terminal. {edit_text}")
}

/// Post `text` from koshi at `Info`, arriving now.
fn post_info(client: &mut Client, text: &str) {
    client.post_core_notification(
        NotificationSeverity::Info,
        text,
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}

/// Post `text` from koshi at `Warning`, arriving now.
fn post_warning(client: &mut Client, text: &str) {
    client.post_core_notification(
        NotificationSeverity::Warning,
        text,
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}
