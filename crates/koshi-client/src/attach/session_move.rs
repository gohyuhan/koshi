//! A move of this terminal from the session it shows to another one.
//!
//! 1. The shown session asks for the move.
//! 2. A thread joins the target and reads it up to its first frame, and every
//!    image that frame shows. The shown session stays on the screen and takes
//!    the keys.
//! 3. [`SessionMover`] asks the [`InputRelay`] to give the keys to the target's
//!    channel. Every key read before that point reaches the shown session, and
//!    every key read after it reaches the target.
//! 4. The attachment of the shown session ends with a [`MovedSession`].
//!
//! A join that another one replaces, and a join that runs past
//! [`MOVE_TIME_LIMIT_DURATION`], has its socket shut down, so its thread ends.
//!
//! A move to a saved server that a pane program asks for starts only after the
//! person answers [`SessionMover::ask_to_move`].

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use koshi_config::layer::ViewerConfigReading;
use koshi_core::command::CliExitCode;
use koshi_core::command_target::SessionReference;
use koshi_core::geometry::PixelCellSize;
use koshi_core::ids::{PaneId, SessionId, TabId};
use koshi_core::notification::{end_sentence, NotificationSeverity};
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_wire::RemoteRequest;
use koshi_ipc::transfer::TransferStop;
use koshi_link::error::CliError;
use koshi_link::progress_line::ProgressLine;
use koshi_link::remote_client::{self, RemoteLink};
use koshi_link::router_client;
use koshi_link::session_end;

use super::link_check::LinkCheck;
use super::paint::ImageCache;
use super::{
    build_incoming_channel, dial_session, read_viewer_config_files, spawn_frame_reader,
    start_link_check, AttachSettings, AttachmentEnding, Home, Incoming, JoinedSession,
    JoinedSessionGuard, SavedServerHandle, SessionSelector, INITIAL_CONNECTION_INDEX,
};
use crate::input::InputReadStamp;
use crate::terminal::TerminalInput;
use crate::Client;

#[cfg(test)]
mod tests;

/// How long the target has to show its first frame.
const MOVE_TIME_LIMIT_DURATION: Duration = Duration::from_secs(30);

/// How often a join that waits for the first frame looks at its stop.
const STOP_CHECK_INTERVAL_DURATION: Duration = Duration::from_millis(100);

/// How long a session that is never shown gets to close the connection after
/// `Leaving`.
const LEAVE_WAIT_DURATION: Duration = Duration::from_secs(1);

/// How long a move runs before the screen says that it is under way.
const SLOW_MOVE_NOTICE_DELAY_DURATION: Duration = Duration::from_millis(500);

/// A joined session whose frames are read onto its own channel.
pub(super) struct ArrivedSession {
    /// The connection, which sends `Leaving` if it is dropped untaken.
    pub(super) joined_session: JoinedSessionGuard<()>,
    /// The answer check of a link to another machine.
    pub(super) link_check: Option<LinkCheck>,
    /// The sender of the channel below.
    pub(super) incoming_sender: mpsc::SyncSender<Incoming>,
    /// The channel the frames of this connection arrive on.
    pub(super) incoming_receiver: mpsc::Receiver<Incoming>,
    /// The events taken off the channel before the attachment runs, with no
    /// image record among them.
    pub(super) first_events: VecDeque<Incoming>,
    /// The image records of this connection, and its newest painted update.
    pub(super) image_cache: ImageCache,
}

impl ArrivedSession {
    /// Open the channel of `joined_session` and start the thread that reads its
    /// frames.
    pub(super) fn from_joined_session(joined_session: JoinedSession) -> Self {
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        let (frame_reader, joined_session) = joined_session.split_reader();
        let (frame_reader, link_check) =
            start_link_check(frame_reader, joined_session.local_address);
        spawn_frame_reader(
            frame_reader,
            INITIAL_CONNECTION_INDEX,
            incoming_sender.clone(),
        );
        let mut joined_session = JoinedSessionGuard::from_joined_session(joined_session);
        joined_session.is_returning = false;
        ArrivedSession {
            joined_session,
            link_check,
            incoming_sender,
            incoming_receiver,
            first_events: VecDeque::new(),
            image_cache: ImageCache::new(),
        }
    }

    /// Take events off the channel until the newest painted update and every
    /// image record it shows have arrived. Painted updates, image chunks, and
    /// the image events `ImageContentStart`, `ImageContentReleased` and
    /// `ImageCacheReset` go to `image_cache`. Every other event goes to
    /// `first_events`, in the order it arrived, and the newest painted update
    /// goes last.
    ///
    /// Example: `Painted` showing image 7, `ImageContentStart` of 7, its last
    /// `ImageChunk` gives `first_events` holding that `Painted` alone, and
    /// `image_cache` holding image 7.
    ///
    /// # Errors
    /// The connection closed, or the session ended it, before a drawable
    /// frame, an image event that [`ImageCache`] refuses, or `dial_stop`
    /// stopped.
    fn read_first_frame(&mut self, dial_stop: &TransferStop) -> Result<(), String> {
        loop {
            let incoming_event = match self
                .incoming_receiver
                .recv_timeout(STOP_CHECK_INTERVAL_DURATION)
            {
                Ok(incoming_event) => incoming_event,
                Err(mpsc::RecvTimeoutError::Timeout)
                    if !dial_stop.get_stop_flag().load(Ordering::SeqCst) =>
                {
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err("it showed no frame".to_string());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("it closed the connection".to_string());
                }
            };
            let is_screen_drawable = match incoming_event {
                Incoming::Frame {
                    session_event_result,
                    ..
                } if super::classify_session_event(&session_event_result).is_some() => {
                    return Err("it closed the connection".to_string());
                }
                Incoming::Painted {
                    received_painted_frame,
                    ..
                } => self
                    .image_cache
                    .adopt_painted_frame(received_painted_frame)
                    .map(|render_snapshot| render_snapshot.is_some()),
                Incoming::ImageChunk {
                    image_chunk_frame, ..
                } => self
                    .image_cache
                    .accept_image_chunk(&image_chunk_frame)
                    .map(|render_snapshot| render_snapshot.is_some()),
                Incoming::Frame {
                    session_event_result: Ok(SessionEvent::ImageContentStart { image_transfer }),
                    ..
                } => self
                    .image_cache
                    .start_image_transfer(image_transfer)
                    .map(|()| false),
                Incoming::Frame {
                    session_event_result:
                        Ok(SessionEvent::ImageContentReleased { image_content_ids }),
                    ..
                } => self
                    .image_cache
                    .release_image_contents(&image_content_ids)
                    .map(|()| false),
                Incoming::Frame {
                    session_event_result: Ok(SessionEvent::ImageCacheReset),
                    ..
                } => {
                    self.image_cache.clear_image_cache();
                    Ok(false)
                }
                other_event => {
                    self.first_events.push_back(other_event);
                    Ok(false)
                }
            }
            .map_err(|image_error| {
                format!("it sent an image this terminal cannot read: {image_error}")
            })?;
            if !is_screen_drawable {
                continue;
            }
            if let Some(received_painted_frame) = self.image_cache.take_painted_frame() {
                self.first_events.push_back(Incoming::Painted {
                    connection_index: INITIAL_CONNECTION_INDEX,
                    received_painted_frame,
                });
            }
            return Ok(());
        }
    }

    /// Leave a session that is never shown: send `Leaving`, give the session
    /// [`LEAVE_WAIT_DURATION`] to close the connection, then end it from this
    /// side.
    fn leave(self, dial_stop: &TransferStop) {
        let ArrivedSession {
            joined_session,
            incoming_sender,
            incoming_receiver,
            ..
        } = self;
        drop(joined_session);
        drop(incoming_sender);
        let leave_deadline = Instant::now() + LEAVE_WAIT_DURATION;
        while incoming_receiver
            .recv_timeout(leave_deadline.saturating_duration_since(Instant::now()))
            .is_ok()
        {}
        dial_stop.end_attempt_connection();
    }
}

/// The session a move arrived at, ready to be shown.
pub(super) struct MovedSession {
    /// Where the session runs.
    pub(super) home: Home,
    /// The session.
    pub(super) session_id: SessionId,
    /// The joined connection, its first frame read.
    pub(super) arrived_session: ArrivedSession,
    /// The viewer config files, read for this attachment.
    pub(super) viewer_config_reading: ViewerConfigReading,
    /// What the move left behind, one `Warning` each on the new screen.
    pub(super) notices: Vec<String>,
    /// The tab the terminal shows after it arrives, or `None` for the one the
    /// session picks.
    pub(super) tab_id: Option<TabId>,
    /// The terminal focus the left attachment last heard of, or `None` when
    /// it heard of none.
    pub(super) is_terminal_focused: Option<bool>,
    /// The session this move started, or `None` for a move to a session that
    /// ran before it.
    pub(super) unshown_started_session: Option<UnshownStartedSession>,
}

/// A session that a move started and that this terminal has not shown.
/// [`UnshownStartedSession::mark_shown`] keeps it running. A drop before that
/// returns at once and ends the session:
///
/// - a session on this machine whose router ends it
///   ([`SessionClaim::is_ended_by_router`](router_client::SessionClaim::is_ended_by_router)):
///   the drop closes the connection that asked for it, and the router ends it;
/// - every other session: on a thread that `session_ends` holds
///   ([`StartedSessionEnds::start_session_end`]).
pub(super) struct UnshownStartedSession {
    /// Where the session runs, and its id. `None` once it is shown.
    started_session: Option<(Home, SessionId)>,
    /// The connection that asked the router of this machine for the session,
    /// or `None` for a session on a server.
    session_claim: Option<router_client::SessionClaim>,
    /// The threads of this terminal that end started sessions.
    session_ends: StartedSessionEnds,
}

impl UnshownStartedSession {
    /// The session `session_id` that a move started in `home`, asked for over
    /// `session_claim` on this machine, and ended as [`UnshownStartedSession`]
    /// states if this terminal never shows it.
    fn from_started_session(
        home: Home,
        session_id: SessionId,
        session_claim: Option<router_client::SessionClaim>,
        session_ends: StartedSessionEnds,
    ) -> Self {
        UnshownStartedSession {
            started_session: Some((home, session_id)),
            session_claim,
            session_ends,
        }
    }

    /// Keep the session running: this terminal shows it. A session on this
    /// machine is claimed from its router ([`router_client::SessionClaim::claim`]).
    /// A claim that cannot be written is logged at warn level.
    pub(super) fn mark_shown(mut self) {
        self.started_session = None;
        let Some(session_claim) = self.session_claim.take() else {
            return;
        };
        if let Err(claim_error) = session_claim.claim() {
            tracing::warn!(%claim_error, "a session that a move started could not be claimed");
        }
    }
}

impl Drop for UnshownStartedSession {
    fn drop(&mut self) {
        let Some((home, session_id)) = self.started_session.take() else {
            return;
        };
        match self.session_claim.take() {
            Some(session_claim) if session_claim.is_ended_by_router() => drop(session_claim),
            _ => self.session_ends.start_session_end(home, session_id),
        }
    }
}

/// The threads of this terminal that can end a session a move started and
/// this terminal never showed: the two threads of each move, and each end of
/// such a session. Every clone holds the same threads.
#[derive(Clone, Default)]
pub(super) struct StartedSessionEnds {
    /// The threads not waited for yet, and the sentences of the ends that
    /// failed.
    end_work: Arc<Mutex<StartedSessionEndWork>>,
}

/// What [`StartedSessionEnds`] holds.
#[derive(Default)]
struct StartedSessionEndWork {
    /// The threads not waited for yet.
    thread_handles: Vec<thread::JoinHandle<()>>,
    /// One sentence per session that was not ended.
    end_failures: Vec<String>,
}

impl StartedSessionEnds {
    /// Lock what this holds. A lock that a panic poisoned is taken as it is.
    fn lock_end_work(&self) -> MutexGuard<'_, StartedSessionEndWork> {
        self.end_work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold `thread_handle` until [`Self::wait_for_session_ends`]. The
    /// handles of threads that already finished leave the list.
    fn hold_thread(&self, thread_handle: thread::JoinHandle<()>) {
        let mut end_work = self.lock_end_work();
        end_work
            .thread_handles
            .retain(|held_thread_handle| !held_thread_handle.is_finished());
        end_work.thread_handles.push(thread_handle);
    }

    /// End the session `session_id` of `home` on a thread this holds
    /// ([`Self::end_session`]). A thread that does not start leaves the end to
    /// this thread.
    fn start_session_end(&self, home: Home, session_id: SessionId) {
        let session_ends = self.clone();
        let thread_home = home.clone();
        let end_spawn = thread::Builder::new()
            .name("koshi-attach-session-end".to_string())
            .spawn(move || session_ends.end_session(&thread_home, session_id));
        match end_spawn {
            Ok(end_thread_handle) => self.hold_thread(end_thread_handle),
            Err(spawn_error) => {
                tracing::warn!(
                    %spawn_error,
                    "a session that a move started is ended on the thread that dropped it"
                );
                self.end_session(&home, session_id);
            }
        }
    }

    /// End the session `session_id` of `home` ([`end_unshown_started_session`]).
    /// A session that no longer runs counts as ended. Any other failure is
    /// logged and kept as one sentence that names the command that ends the
    /// session. Example: `Session session-<uuid> was started by a move and never
    /// shown, and koshi could not end it: <error>. End it with \`koshi
    /// kill-session session-<uuid>\`.`
    fn end_session(&self, home: &Home, session_id: SessionId) {
        let end_error = match end_unshown_started_session(home, session_id) {
            Ok(())
            | Err(
                CliError::SessionNotFound { .. }
                | CliError::RemoteRequestFailed {
                    exit_code: CliExitCode::SessionNotFound,
                    ..
                },
            ) => return,
            Err(end_error) => end_error,
        };
        tracing::warn!(
            %session_id,
            %end_error,
            "a session that a move started and never showed was not ended"
        );
        let kill_command = match home {
            Home::Local { .. } => format!("koshi kill-session {session_id}"),
            Home::Remote {
                saved_server_handle,
            } => format!(
                "koshi --remote {} kill-session {session_id}",
                saved_server_handle
                    .list_known_addresses()
                    .get_first_address()
            ),
        };
        let end_failure = format!(
            "{} End it with `{kill_command}`.",
            end_sentence(&format!(
                "Session {session_id} was started by a move and never shown, and koshi could not end it: {end_error}"
            ))
        );
        self.lock_end_work().end_failures.push(end_failure);
    }

    /// Whether a thread this holds still runs.
    pub(super) fn has_running_thread(&self) -> bool {
        self.lock_end_work()
            .thread_handles
            .iter()
            .any(|thread_handle| !thread_handle.is_finished())
    }

    /// Wait for every thread this holds, also each one a waited thread adds,
    /// then hand back the sentences of the ends that failed, oldest first.
    pub(super) fn wait_for_session_ends(&self) -> Vec<String> {
        loop {
            let thread_handles = std::mem::take(&mut self.lock_end_work().thread_handles);
            if thread_handles.is_empty() {
                break;
            }
            for thread_handle in thread_handles {
                let _ = thread_handle.join();
            }
        }
        std::mem::take(&mut self.lock_end_work().end_failures)
    }
}

/// End the session `session_id` of `home`, which a move started and this
/// terminal never showed: on this machine as `koshi kill-session` ends one
/// ([`session_end::end_session`]), and on a server with
/// [`RemoteRequest::KillSession`].
///
/// # Errors
/// What ending the session gives.
fn end_unshown_started_session(home: &Home, session_id: SessionId) -> Result<(), CliError> {
    match home {
        Home::Local {
            runtime_directory, ..
        } => session_end::end_session(runtime_directory, None, session_id, None)
            .map(|_session_end_report| ()),
        Home::Remote {
            saved_server_handle,
        } => saved_server_handle
            .refresh_saved_server()
            .map_err(CliError::from)
            .and_then(|saved_server| {
                let kill_session_request = RemoteRequest::KillSession {
                    session_reference: Some(SessionReference::SessionId(session_id)),
                };
                let (_gap_notes, request_result) = remote_client::submit_remote_request_to_server(
                    &saved_server,
                    kill_session_request,
                )?;
                remote_client::read_session_ended_answer(request_result?)
                    .map(|_session_end_report| ())
            }),
    }
}

impl fmt::Debug for MovedSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MovedSession")
            .field("session_id", &self.session_id)
            .field("notices", &self.notices)
            .finish_non_exhaustive()
    }
}

/// What the threads of a move, and the [`InputRelay`], report to the loop.
pub(super) enum SessionMoveReport {
    /// The move runs longer than [`SLOW_MOVE_NOTICE_DELAY_DURATION`].
    Slow {
        /// Whether another move took this one's place.
        is_cancelled: Arc<AtomicBool>,
    },
    /// The target showed its first frame, or the move failed for the text
    /// here.
    Ended {
        /// Whether another move took this one's place.
        is_cancelled: Arc<AtomicBool>,
        /// The arrived session, or why there is none.
        move_result: Result<Box<MovedSession>, MoveFailure>,
    },
    /// The keys read from here on go to the target.
    InputMoved,
}

/// The session a move joins.
pub(super) enum MoveTarget {
    /// The session named, or `None` for the only session of a saved server.
    Session(Option<SessionSelector>),
    /// A session that the move starts.
    NewSession,
}

/// What joining a target takes.
pub(super) struct MoveRequest {
    /// Where the target runs.
    pub(super) home: Home,
    /// The session to join there.
    pub(super) target: MoveTarget,
    /// The tab to show after the move, or `None` for the one the session
    /// picks.
    pub(super) tab_id: Option<TabId>,
    /// What the messages call the target, such as `session work on desk`.
    pub(super) target_label: String,
    /// What this terminal asks of the session at its attach.
    pub(super) attach_settings: AttachSettings,
    /// The size of one cell of this terminal.
    pub(super) cell_size: Option<PixelCellSize>,
    /// The folder of this user's config files.
    pub(super) config_directory: Option<PathBuf>,
}

/// Why a move failed, and what the person does next.
pub(super) struct MoveFailure {
    /// Why, with no period at its end.
    pub(super) reason: String,
    /// What the person does next.
    pub(super) next_step: NextStep,
}

/// What a person does after a failed move.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NextStep {
    /// Look at the sessions that run, in the session list.
    SeeSessions,
    /// Check that the machine of the target answers, then move again from the
    /// session list.
    CheckMachine,
    /// Move again from the session list.
    TryAgain,
    /// These whole sentences.
    Text(String),
}

impl NextStep {
    /// The whole sentences of this step, where `list_opening` names how the
    /// session list opens, such as `press Alt+o`.
    fn format_sentences(&self, list_opening: &str) -> String {
        match self {
            NextStep::SeeSessions => {
                format!("To see the sessions that run, {list_opening}.")
            }
            NextStep::CheckMachine => format!(
                "Check that its machine is on and reachable. Then {list_opening} and pick it again."
            ),
            NextStep::TryAgain => format!("To try again, {list_opening}."),
            NextStep::Text(sentences) => sentences.clone(),
        }
    }
}

/// The next step after a dial or a join of a target of `home` that no answer
/// came from: the machine, when it is another one.
fn build_no_answer_step(home: &Home) -> NextStep {
    match home {
        Home::Local { .. } => NextStep::SeeSessions,
        Home::Remote { .. } => NextStep::CheckMachine,
    }
}

/// What a move to a target of `home` that ended with `dial_error` says.
fn build_move_failure(dial_error: &CliError, home: &Home) -> MoveFailure {
    let next_step = match dial_error {
        CliError::SessionNotFound { .. } | CliError::RemoteStartUnanswered { .. } => {
            NextStep::SeeSessions
        }
        CliError::AccessRefused { .. } | CliError::ConnectionTokenRefused { .. } => NextStep::Text(
            "Ask the owner of that server for a new invite, then run `koshi join --invite`."
                .to_string(),
        ),
        CliError::Runtime { .. } => NextStep::TryAgain,
        _ => build_no_answer_step(home),
    };
    MoveFailure {
        reason: dial_error.to_string(),
        next_step,
    }
}

/// The only session that the saved server of `saved_server_handle` runs for
/// this machine's secret. `dial_stop` ends the dial.
///
/// # Errors
/// Why there is not exactly one.
fn find_only_session(
    home: &Home,
    saved_server_handle: &SavedServerHandle,
    dial_stop: &TransferStop,
) -> Result<SessionSelector, MoveFailure> {
    let build_failure = |dial_error: CliError| build_move_failure(&dial_error, home);
    let saved_server = saved_server_handle
        .refresh_saved_server()
        .map_err(|lookup_error| build_failure(lookup_error.into()))?;
    let server_label = remote_client::format_saved_server_label(&saved_server);
    let (mut server_connection, _) = remote_client::connect_saved_server(
        &saved_server,
        Some(remote_client::REPLY_TIMEOUT_DURATION),
        Some(dial_stop),
        None,
    )
    .map_err(|dial_error| build_failure(dial_error.into()))?;
    let remote_session_listing = remote_client::list_remote_sessions(&mut server_connection)
        .map_err(|dial_error| build_failure(dial_error.into()))?;
    match remote_session_listing.session_rows.as_slice() {
        [] => Err(MoveFailure {
            reason: "that server runs no session for you".to_string(),
            next_step: NextStep::Text(format!("Run `koshi --remote {server_label}` to start one.")),
        }),
        [session_row] => Ok(SessionSelector::SessionId(session_row.session_id)),
        session_rows => {
            let session_names: Vec<String> = session_rows
                .iter()
                .map(|session_row| sanitize_reported_text(&session_row.session_name))
                .collect();
            Err(MoveFailure {
                reason: format!(
                    "that server runs {} sessions: {}",
                    session_rows.len(),
                    session_names.join(", ")
                ),
                next_step: NextStep::Text(format!(
                    "Name one: run `koshi join --remote {server_label} <name>`."
                )),
            })
        }
    }
}

/// Join the target of `move_request` and read its first frame. `dial_stop`
/// ends each wait on its connection, and leaves the wait for the answer to a
/// start that was sent running. A session this starts ends through
/// `session_ends` when the join fails after it, or when this terminal never
/// shows it ([`UnshownStartedSession`]).
///
/// # Errors
/// Why, and what the person does next.
fn join_target(
    move_request: MoveRequest,
    dial_stop: &TransferStop,
    session_ends: &StartedSessionEnds,
) -> Result<Box<MovedSession>, MoveFailure> {
    let config_directory = move_request.config_directory.as_deref();
    let viewer_config_reading = read_viewer_config_files(
        config_directory,
        koshi_link::config::load_app_config_file(config_directory),
        None,
    );
    let app_config_layer = viewer_config_reading.find_startup_app_config_layer();
    let client_config = koshi_link::config::resolve_client_config(app_config_layer.cloned());
    let shared_sessions_base_directory =
        koshi_link::config::resolve_shared_sessions_base_directory_for_layer(app_config_layer);
    let (session_selector, opened_connection, unshown_started_session) =
        match (move_request.target, &move_request.home) {
            (MoveTarget::Session(Some(session_selector)), _) => (session_selector, None, None),
            (
                MoveTarget::Session(None),
                Home::Remote {
                    saved_server_handle,
                },
            ) => (
                find_only_session(&move_request.home, saved_server_handle, dial_stop)?,
                None,
                None,
            ),
            (MoveTarget::Session(None), Home::Local { .. }) => {
                return Err(MoveFailure {
                    reason: "it names no session".to_string(),
                    next_step: build_no_answer_step(&move_request.home),
                })
            }
            (MoveTarget::NewSession, home) => {
                let (started_session_id, opened_connection, session_claim) =
                    match start_session(home, dial_stop)? {
                        StartedSession::Local {
                            session_id,
                            session_claim,
                        } => (session_id, None, Some(session_claim)),
                        StartedSession::Remote {
                            session_id,
                            remote_link,
                            saved_server,
                        } => (session_id, Some((*remote_link, saved_server)), None),
                    };
                (
                    SessionSelector::SessionId(started_session_id),
                    opened_connection,
                    Some(UnshownStartedSession::from_started_session(
                        home.clone(),
                        started_session_id,
                        session_claim,
                        session_ends.clone(),
                    )),
                )
            }
        };
    let joined_session = dial_session(
        &move_request.home,
        &session_selector,
        None,
        AttachSettings {
            max_frames_per_second: client_config.max_frames_per_second,
            ..move_request.attach_settings
        },
        move_request.cell_size,
        shared_sessions_base_directory.as_deref(),
        client_config.remote_link_timeout_ms,
        &client_config.remote_servers,
        client_config.notifications.should_show_system_notifications,
        opened_connection,
        false,
        Some(dial_stop),
    )
    .map_err(|dial_error| build_move_failure(&dial_error, &move_request.home))?;
    let session_id = joined_session.attach_answer.session_id;
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);
    if let Err(failure_text) = arrived_session.read_first_frame(dial_stop) {
        arrived_session.leave(dial_stop);
        return Err(MoveFailure {
            reason: failure_text,
            next_step: build_no_answer_step(&move_request.home),
        });
    }
    // The attachment owns the connection from here.
    dial_stop.clear_attempt_connection();
    Ok(Box::new(MovedSession {
        home: move_request.home,
        session_id,
        arrived_session,
        viewer_config_reading,
        notices: Vec::new(),
        is_terminal_focused: None,
        tab_id: move_request.tab_id,
        unshown_started_session,
    }))
}

/// A session that [`start_session`] started.
enum StartedSession {
    /// A session on this machine.
    Local {
        session_id: SessionId,
        /// The connection that asked the router for the session
        /// ([`router_client::request_claimed_session`]).
        session_claim: router_client::SessionClaim,
    },
    /// A session on a server.
    Remote {
        session_id: SessionId,
        /// The connection that started the session. The attach goes over it.
        remote_link: Box<RemoteLink>,
        /// The server record that the start read.
        saved_server: SavedServer,
    },
}

/// Start a session on the machine of `home`, as `koshi` and
/// `koshi --remote` start one. Once `dial_stop` is stopped,
/// no request to start a session goes out. On this machine, a stop after the
/// request left closes its connection, and the router ends the session it
/// started. On a server, a stop after the request left leaves the wait for its
/// answer running, so the started session is known
/// ([`remote_client::start_remote_session`]).
///
/// # Errors
/// Why no session started, and what the person does next.
fn start_session(home: &Home, dial_stop: &TransferStop) -> Result<StartedSession, MoveFailure> {
    let build_failure = |start_error: CliError| build_move_failure(&start_error, home);
    match home {
        Home::Local {
            runtime_directory, ..
        } => {
            let (session_id, session_claim) =
                router_client::request_claimed_session(runtime_directory, dial_stop)
                    .map_err(build_failure)?;
            Ok(StartedSession::Local {
                session_id,
                session_claim,
            })
        }
        Home::Remote {
            saved_server_handle,
        } => {
            let saved_server = saved_server_handle
                .refresh_saved_server()
                .map_err(|lookup_error| build_failure(lookup_error.into()))?;
            let remote_session_start = remote_client::start_remote_session(
                &saved_server,
                None,
                &mut ProgressLine::silent(),
                Some(dial_stop),
            )
            .map_err(|dial_error| build_failure(dial_error.into()))?;
            Ok(StartedSession::Remote {
                session_id: remote_session_start.started_session.session_id,
                remote_link: Box::new(remote_session_start.remote_link),
                saved_server: remote_session_start.saved_server,
            })
        }
    }
}

/// Run `join` on its own thread, and report its end on `incoming_sender`,
/// after `time_limit` at the latest. At `time_limit`, `dial_stop` ends the
/// join's connection. A join that ends after its report is dropped, so its
/// connection says `Leaving`. `session_ends` holds both threads.
fn spawn_move(
    join: impl FnOnce(&TransferStop) -> Result<Box<MovedSession>, MoveFailure> + Send + 'static,
    time_limit: Duration,
    no_answer_step: NextStep,
    incoming_sender: mpsc::SyncSender<Incoming>,
    is_cancelled: Arc<AtomicBool>,
    dial_stop: Arc<TransferStop>,
    session_ends: &StartedSessionEnds,
) -> io::Result<()> {
    let (result_sender, result_receiver) = mpsc::sync_channel(1);
    let join_dial_stop = Arc::clone(&dial_stop);
    // A join thread that does not start drops `result_sender`, which the watch
    // thread reports as a failed move.
    let join_spawn = thread::Builder::new()
        .name("koshi-attach-move-join".to_string())
        .spawn(move || {
            let _ = result_sender.send(join(&join_dial_stop));
        });
    match join_spawn {
        Ok(join_thread_handle) => session_ends.hold_thread(join_thread_handle),
        Err(spawn_error) => tracing::warn!(%spawn_error, "a move did not start its join"),
    }
    let watch_thread_handle = thread::Builder::new()
        .name("koshi-attach-move".to_string())
        .spawn(move || {
            let notice_delay = SLOW_MOVE_NOTICE_DELAY_DURATION.min(time_limit);
            let mut receive_result = result_receiver.recv_timeout(notice_delay);
            if matches!(receive_result, Err(mpsc::RecvTimeoutError::Timeout)) {
                let _ = incoming_sender.send(Incoming::SessionMove(SessionMoveReport::Slow {
                    is_cancelled: Arc::clone(&is_cancelled),
                }));
                receive_result = result_receiver.recv_timeout(time_limit - notice_delay);
            }
            let move_result = match receive_result {
                Ok(move_result) => move_result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    dial_stop.stop();
                    Err(MoveFailure {
                        reason: format!(
                            "it did not answer within {} seconds",
                            time_limit.as_secs()
                        ),
                        next_step: no_answer_step,
                    })
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(MoveFailure {
                    reason: "the join stopped on an internal error".to_string(),
                    next_step: no_answer_step,
                }),
            };
            let _ = incoming_sender.send(Incoming::SessionMove(SessionMoveReport::Ended {
                is_cancelled,
                move_result,
            }));
        })?;
    session_ends.hold_thread(watch_thread_handle);
    Ok(())
}

/// The thread that hands this terminal's input to the attachment on the
/// screen. It lives as long as the terminal does.
#[derive(Clone)]
pub(super) struct InputRelay {
    /// Where the terminal reader and the close watch put what they read.
    input_sender: mpsc::SyncSender<TerminalInput>,
    /// The channel the relay turns to at the next marker.
    next_target_sender: mpsc::Sender<mpsc::SyncSender<Incoming>>,
}

impl InputRelay {
    /// Start the relay, handing input to `incoming_sender`.
    pub(super) fn start(mut incoming_sender: mpsc::SyncSender<Incoming>) -> Self {
        let (input_sender, input_receiver) = super::build_input_channel();
        let (next_target_sender, next_target_receiver) = mpsc::channel();
        thread::Builder::new()
            .name("koshi-attach-input".to_string())
            .spawn(move || {
                for terminal_input in input_receiver {
                    // An input with no event is the marker of a move.
                    if terminal_input.runtime_events.is_empty() {
                        if let Ok(next_sender) = next_target_receiver.try_recv() {
                            let _ = incoming_sender
                                .send(Incoming::SessionMove(SessionMoveReport::InputMoved));
                            incoming_sender = next_sender;
                            continue;
                        }
                    }
                    if incoming_sender
                        .send(Incoming::Input(Box::new(terminal_input)))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("spawn attach input relay thread");
        InputRelay {
            input_sender,
            next_target_sender,
        }
    }

    /// The sender the terminal reader and the close watch write to.
    pub(super) fn get_input_sender(&self) -> mpsc::SyncSender<TerminalInput> {
        self.input_sender.clone()
    }

    /// Put the marker behind the input already read. Returns `false` when the
    /// queue is full.
    fn send_marker(&self) -> bool {
        self.input_sender
            .try_send(TerminalInput {
                runtime_events: Vec::new(),
                read_stamp: InputReadStamp {
                    read_at: std::time::Instant::now(),
                    painted_input_pane_moved_by_others_count: 0,
                },
            })
            .is_ok()
    }
}

/// Where the move of this attachment stands.
enum PendingMove {
    /// The target is being joined.
    Joining {
        /// What the messages call the target.
        target_label: String,
        /// Set once another move takes this one's place.
        is_cancelled: Arc<AtomicBool>,
        /// The connection of the join.
        dial_stop: Arc<TransferStop>,
        /// How the shown session ended while the join ran.
        held_ending: Option<AttachmentEnding>,
    },
    /// The target arrived and the input is being handed over.
    Arrived {
        /// The session to show next.
        moved_session: Box<MovedSession>,
        /// Whether the marker is in the input queue.
        is_marker_sent: bool,
    },
}

/// A move to a saved server that waits for the person's answer.
pub(super) struct AskedMove {
    /// The saved server.
    pub(super) home: Home,
    /// The session, or `None` for the only session of the server.
    pub(super) session_selector: Option<SessionSelector>,
    /// What the messages call the target.
    pub(super) target_label: String,
}

/// The move of one attachment, at most one at a time.
pub(super) struct SessionMover {
    /// The relay the keys of this terminal go through.
    input_relay: InputRelay,
    /// The move under way.
    pending_move: Option<PendingMove>,
    /// The move that the question on the screen asks about.
    asked_move: Option<AskedMove>,
    /// Whether the person denied a move. No further question is asked.
    is_asking_refused: bool,
    /// Whether this attachment already said that a server is not saved.
    has_reported_unknown_server: bool,
    /// The threads of this terminal that end started sessions.
    session_ends: StartedSessionEnds,
}

impl SessionMover {
    /// A mover with no move under way, whose moves hold their threads in
    /// `session_ends`.
    pub(super) fn from_input_relay(
        input_relay: InputRelay,
        session_ends: StartedSessionEnds,
    ) -> Self {
        SessionMover {
            input_relay,
            pending_move: None,
            asked_move: None,
            is_asking_refused: false,
            has_reported_unknown_server: false,
            session_ends,
        }
    }

    /// Start the move of `move_request`, whose reports go to
    /// `incoming_sender`. It takes the place of a move still joining, and keeps
    /// the ending that move held. A move that arrived stands.
    ///
    /// Returns the held ending of the shown session when the move cannot
    /// start: the attachment ends with it, and nothing is posted. With no held
    /// ending, a move that cannot start posts a `Warning` and returns `None`.
    #[must_use]
    pub(super) fn start_move(
        &mut self,
        client: &mut Client,
        move_request: MoveRequest,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Option<AttachmentEnding> {
        if let Some(PendingMove::Arrived { .. }) = self.pending_move {
            return None;
        }
        let held_ending = self.cancel_move().and_then(|(_, held_ending)| held_ending);
        let target_label = move_request.target_label.clone();
        let is_cancelled = Arc::new(AtomicBool::new(false));
        let dial_stop = Arc::new(TransferStop::default());
        let no_answer_step = build_no_answer_step(&move_request.home);
        let join_session_ends = self.session_ends.clone();
        let move_spawn = spawn_move(
            move |dial_stop| join_target(move_request, dial_stop, &join_session_ends),
            MOVE_TIME_LIMIT_DURATION,
            no_answer_step,
            incoming_sender,
            Arc::clone(&is_cancelled),
            Arc::clone(&dial_stop),
            &self.session_ends,
        );
        if let Err(spawn_error) = move_spawn {
            if held_ending.is_none() {
                post_move_message(
                    client,
                    NotificationSeverity::Warning,
                    &end_sentence(&format!(
                        "Could not move to {target_label}. You are still in this session: {spawn_error}"
                    )),
                );
            }
            return held_ending;
        }
        self.pending_move = Some(PendingMove::Joining {
            target_label,
            is_cancelled,
            dial_stop,
            held_ending,
        });
        None
    }

    /// Drop the join under way and end its connection. Returns its target label
    /// and the ending it held. A move that arrived stands.
    fn cancel_move(&mut self) -> Option<(String, Option<AttachmentEnding>)> {
        match self.pending_move.take() {
            Some(PendingMove::Joining {
                target_label,
                is_cancelled,
                dial_stop,
                held_ending,
            }) => {
                is_cancelled.store(true, Ordering::SeqCst);
                dial_stop.stop();
                Some((target_label, held_ending))
            }
            pending_move => {
                self.pending_move = pending_move;
                None
            }
        }
    }

    /// Cancel the move under way: the person asked for the session on the
    /// screen. Returns the ending the shown session held while the move ran,
    /// and the attachment ends with it. With no held ending, says on `client`
    /// that the move is cancelled and returns `None`.
    #[must_use]
    pub(super) fn stay(&mut self, client: &mut Client) -> Option<AttachmentEnding> {
        let (target_label, held_ending) = self.cancel_move()?;
        if held_ending.is_none() {
            post_move_message(
                client,
                NotificationSeverity::Info,
                &format!("Cancelled the move to {target_label}. You are still in this session."),
            );
        }
        held_ending
    }

    /// Ask the person whether this terminal moves to `session_argument` on the
    /// saved server `server_reference`, as the program of `pane_id` in the
    /// session `session_name` asked. Nothing is dialed. One question waits at
    /// a time, and after a `Deny` none is asked. A server that this user did
    /// not save is named once.
    pub(super) fn ask_to_move(
        &mut self,
        client: &mut Client,
        server_reference: &str,
        session_argument: Option<&str>,
        pane_id: Option<PaneId>,
        session_name: &str,
    ) {
        if self.is_asking_refused
            || (self.asked_move.is_some() && client.has_move_request_question())
        {
            return;
        }
        let shown_server = sanitize_reported_text(server_reference);
        let shown_asker = match pane_id {
            Some(pane_id) => format!(
                "{} of session {}",
                pane_id.format_short_label(),
                sanitize_reported_text(session_name)
            ),
            None => format!("Session {}", sanitize_reported_text(session_name)),
        };
        let target_label = match session_argument {
            Some(session_argument) => format!(
                "session {} on {shown_server}",
                sanitize_reported_text(session_argument)
            ),
            None => format!("a session on {shown_server}"),
        };
        let saved_server_handle = remote_client::resolve_server(server_reference)
            .ok()
            .and_then(|saved_server| {
                SavedServerHandle::from_user_store(
                    saved_server.server_addresses,
                    saved_server.certificate_fingerprint,
                )
                .ok()
            });
        let Some(saved_server_handle) = saved_server_handle else {
            if !self.has_reported_unknown_server {
                self.has_reported_unknown_server = true;
                post_move_message(
                    client,
                    NotificationSeverity::Warning,
                    &format!(
                        "You have no saved server {shown_server}, so this terminal did not move. \
                         Run `koshi remote list`. {shown_asker} asked for {target_label}."
                    ),
                );
            }
            return;
        };
        let question_text = format!("{shown_asker} asks to move this terminal to {target_label}");
        if !client.post_move_request_notification(&question_text, SystemTime::now()) {
            post_move_message(
                client,
                NotificationSeverity::Warning,
                &format!(
                    "{question_text}. Too many questions wait, so it was not asked. Answer them, \
                     then run the command again."
                ),
            );
            return;
        }
        self.asked_move = Some(AskedMove {
            home: Home::Remote {
                saved_server_handle,
            },
            session_selector: session_argument.map(super::build_session_selector),
            target_label,
        });
    }

    /// Take the person's answer to the question. Returns the move to start
    /// after an `Allow`. After a `Deny`, says on `client` that the terminal
    /// stays and that no further question comes.
    pub(super) fn answer_move_question(
        &mut self,
        client: &mut Client,
        is_allowed: bool,
    ) -> Option<AskedMove> {
        let asked_move = self.asked_move.take();
        if !is_allowed {
            self.is_asking_refused = true;
            post_move_message(
                client,
                NotificationSeverity::Info,
                &format!(
                    "This terminal stays. No pane can ask it to move to a server until it detaches \
                     or moves. To go there yourself, {} and pick the session in the list.",
                    client.describe_session_list_opening()
                ),
            );
            return None;
        }
        asked_move
    }

    /// Keep `attachment_ending` of the shown session while a move joins, and
    /// give it back when no move runs. A move holds the first ending and drops
    /// each ending that comes after it: `Quit` and then the closed connection
    /// end the attachment as `SessionEnded`. A move that arrived drops the
    /// ending.
    pub(super) fn hold_ending(
        &mut self,
        attachment_ending: AttachmentEnding,
    ) -> Option<AttachmentEnding> {
        match &mut self.pending_move {
            Some(PendingMove::Joining { held_ending, .. }) => {
                held_ending.get_or_insert(attachment_ending);
                None
            }
            Some(PendingMove::Arrived { .. }) => None,
            None => Some(attachment_ending),
        }
    }

    /// Put the marker in the input queue if a full queue refused it.
    pub(super) fn send_waiting_marker(&mut self) {
        if let Some(PendingMove::Arrived { is_marker_sent, .. }) = &mut self.pending_move {
            if !*is_marker_sent {
                *is_marker_sent = self.input_relay.send_marker();
            }
        }
    }

    /// Take one report of the move. Returns how the shown attachment ends, when
    /// this report ends it. A move that fails gives back the ending the shown
    /// session held, and posts nothing. With no held ending, a failed move
    /// posts a `Warning` that names the target and the reason.
    pub(super) fn handle_report(
        &mut self,
        client: &mut Client,
        session_move_report: SessionMoveReport,
    ) -> Option<AttachmentEnding> {
        match session_move_report {
            SessionMoveReport::Slow { is_cancelled } => {
                if let (false, Some(PendingMove::Joining { target_label, .. })) =
                    (is_cancelled.load(Ordering::SeqCst), &self.pending_move)
                {
                    post_move_message(
                        client,
                        NotificationSeverity::Info,
                        &format!(
                            "Moving to {target_label}. It has not answered yet. To stay, {} and \
                             open the session on the screen.",
                            client.describe_session_list_opening()
                        ),
                    );
                }
                None
            }
            SessionMoveReport::Ended {
                is_cancelled,
                move_result,
            } => {
                if is_cancelled.load(Ordering::SeqCst) {
                    drop(move_result);
                    return None;
                }
                let pending_move = self.pending_move.take();
                let Some(PendingMove::Joining {
                    target_label,
                    held_ending,
                    ..
                }) = pending_move
                else {
                    self.pending_move = pending_move;
                    drop(move_result);
                    return None;
                };
                match move_result {
                    Ok(moved_session) => {
                        let _ = self
                            .input_relay
                            .next_target_sender
                            .send(moved_session.arrived_session.incoming_sender.clone());
                        self.pending_move = Some(PendingMove::Arrived {
                            moved_session,
                            is_marker_sent: false,
                        });
                        self.send_waiting_marker();
                        None
                    }
                    Err(move_failure) => {
                        if held_ending.is_some() {
                            return held_ending;
                        }
                        let next_step = move_failure
                            .next_step
                            .format_sentences(&client.describe_session_list_opening());
                        post_move_message(
                            client,
                            NotificationSeverity::Warning,
                            &format!(
                                "Could not move to {target_label}: {}. You are still in this \
                                 session. {next_step}",
                                move_failure.reason.trim_end_matches('.'),
                            ),
                        );
                        None
                    }
                }
            }
            SessionMoveReport::InputMoved => match self.pending_move.take() {
                Some(PendingMove::Arrived { moved_session, .. }) => {
                    Some(AttachmentEnding::SwitchSession(moved_session))
                }
                pending_move => {
                    self.pending_move = pending_move;
                    None
                }
            },
        }
    }
}

/// Post `message_text` on `client` at `severity`.
fn post_move_message(client: &mut Client, severity: NotificationSeverity, message_text: &str) {
    client.post_core_notification(severity, message_text, NonZeroU32::MIN, SystemTime::now());
}

impl Drop for SessionMover {
    fn drop(&mut self) {
        self.cancel_move();
    }
}
