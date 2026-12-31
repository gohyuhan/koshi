//! A move of this terminal from the session it shows to another one.
//!
//! 1. The shown session asks for the move.
//! 2. A thread joins the target and reads it up to its first frame. The shown
//!    session stays on the screen and takes the keys.
//! 3. [`SessionMover`] asks the [`InputRelay`] to give the keys to the target's
//!    channel. Every key read before that point reaches the shown session, and
//!    every key read after it reaches the target.
//! 4. The attachment of the shown session ends with a [`MovedSession`].

use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, SystemTime};

use koshi_config::layer::ViewerConfigReading;
use koshi_core::geometry::PixelCellSize;
use koshi_core::ids::SessionId;
use koshi_core::notification::NotificationSeverity;

use super::link_check::LinkCheck;
use super::{
    build_incoming_channel, dial_session, read_viewer_config_files, spawn_frame_reader,
    start_link_check, AttachSettings, AttachmentEnding, Home, Incoming, JoinedSession,
    JoinedSessionGuard, SessionSelector, INITIAL_CONNECTION_INDEX,
};
use crate::input::InputReadStamp;
use crate::terminal::TerminalInput;
use crate::Client;

#[cfg(test)]
mod tests;

/// How long the target has to show its first frame.
const MOVE_TIME_LIMIT_DURATION: Duration = Duration::from_secs(30);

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
    /// The events taken off the channel before the attachment runs.
    pub(super) first_events: VecDeque<Incoming>,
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
        }
    }

    /// Take events off the channel up to and including the first painted
    /// frame.
    ///
    /// # Errors
    /// The connection closed, or the session ended it, before a frame.
    fn read_first_frame(&mut self) -> Result<(), String> {
        loop {
            let Ok(incoming_event) = self.incoming_receiver.recv() else {
                return Err("it closed the connection".to_string());
            };
            match &incoming_event {
                Incoming::Frame {
                    session_event_result,
                    ..
                } if super::classify_session_event(session_event_result).is_some() => {
                    return Err("it closed the connection".to_string());
                }
                Incoming::Painted { .. } => {
                    self.first_events.push_back(incoming_event);
                    return Ok(());
                }
                _ => self.first_events.push_back(incoming_event),
            }
        }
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
    /// The terminal focus the left attachment last heard of, or `None` when
    /// it heard of none.
    pub(super) is_terminal_focused: Option<bool>,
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
        move_result: Result<Box<MovedSession>, String>,
    },
    /// The keys read from here on go to the target.
    InputMoved,
}

/// What joining a target takes.
pub(super) struct MoveRequest {
    /// Where the target runs.
    pub(super) home: Home,
    /// The target.
    pub(super) session_id: SessionId,
    /// What this terminal asks of the session at its attach.
    pub(super) attach_settings: AttachSettings,
    /// The size of one cell of this terminal.
    pub(super) cell_size: Option<PixelCellSize>,
    /// The folder of this user's config files.
    pub(super) config_directory: Option<PathBuf>,
}

/// Join the target of `move_request` and read its first frame.
///
/// # Errors
/// The text that says why.
fn join_target(move_request: MoveRequest) -> Result<Box<MovedSession>, String> {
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
    let joined_session = dial_session(
        &move_request.home,
        &SessionSelector::SessionId(move_request.session_id),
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
        None,
        false,
    )
    .map_err(|dial_error| dial_error.to_string())?;
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);
    arrived_session.read_first_frame()?;
    Ok(Box::new(MovedSession {
        home: move_request.home,
        session_id: move_request.session_id,
        arrived_session,
        viewer_config_reading,
        notices: Vec::new(),
        is_terminal_focused: None,
    }))
}

/// Run `join` on its own thread, and report its end on `incoming_sender`,
/// after `time_limit` at the latest. A join that ends after that is dropped, so
/// its connection says `Leaving`.
fn spawn_move(
    join: impl FnOnce() -> Result<Box<MovedSession>, String> + Send + 'static,
    time_limit: Duration,
    incoming_sender: mpsc::SyncSender<Incoming>,
    is_cancelled: Arc<AtomicBool>,
) {
    let (result_sender, result_receiver) = mpsc::sync_channel(1);
    let join_spawn = thread::Builder::new()
        .name("koshi-attach-move-join".to_string())
        .spawn(move || {
            let _ = result_sender.send(join());
        });
    let watch_spawn = thread::Builder::new()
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
                Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                    "it did not answer within {} seconds",
                    time_limit.as_secs()
                )),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err("the join stopped on an internal error".to_string())
                }
            };
            let _ = incoming_sender.send(Incoming::SessionMove(SessionMoveReport::Ended {
                is_cancelled,
                move_result,
            }));
        });
    join_spawn.expect("spawn attach move join thread");
    watch_spawn.expect("spawn attach move thread");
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
        /// The target.
        session_id: SessionId,
        /// Set once another move takes this one's place.
        is_cancelled: Arc<AtomicBool>,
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

/// The move of one attachment, at most one at a time.
pub(super) struct SessionMover {
    /// The relay the keys of this terminal go through.
    input_relay: InputRelay,
    /// The move under way.
    pending_move: Option<PendingMove>,
}

impl SessionMover {
    /// A mover with no move under way.
    pub(super) fn from_input_relay(input_relay: InputRelay) -> Self {
        SessionMover {
            input_relay,
            pending_move: None,
        }
    }

    /// Start the move of `move_request`, whose reports go to
    /// `incoming_sender`. It takes the place of a move still joining. A move
    /// that arrived stands.
    pub(super) fn start_move(
        &mut self,
        move_request: MoveRequest,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) {
        if let Some(PendingMove::Arrived { .. }) = self.pending_move {
            return;
        }
        self.cancel_move();
        let session_id = move_request.session_id;
        let is_cancelled = Arc::new(AtomicBool::new(false));
        spawn_move(
            move || join_target(move_request),
            MOVE_TIME_LIMIT_DURATION,
            incoming_sender,
            Arc::clone(&is_cancelled),
        );
        self.pending_move = Some(PendingMove::Joining {
            session_id,
            is_cancelled,
            held_ending: None,
        });
    }

    /// Drop the move under way. Its connection says `Leaving`.
    fn cancel_move(&mut self) {
        if let Some(PendingMove::Joining { is_cancelled, .. }) = self.pending_move.take() {
            is_cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// Keep `attachment_ending` of the shown session while a move runs, and
    /// give it back when none does.
    pub(super) fn hold_ending(
        &mut self,
        attachment_ending: AttachmentEnding,
    ) -> Option<AttachmentEnding> {
        match &mut self.pending_move {
            Some(PendingMove::Joining { held_ending, .. }) => {
                *held_ending = Some(attachment_ending);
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
    /// this report ends it.
    pub(super) fn handle_report(
        &mut self,
        client: &mut Client,
        session_move_report: SessionMoveReport,
    ) -> Option<AttachmentEnding> {
        match session_move_report {
            SessionMoveReport::Slow { is_cancelled } => {
                if let (false, Some(PendingMove::Joining { session_id, .. })) =
                    (is_cancelled.load(Ordering::SeqCst), &self.pending_move)
                {
                    client.post_core_notification(
                        NotificationSeverity::Info,
                        &format!("moving to session {session_id}; it has not answered yet"),
                        NonZeroU32::MIN,
                        SystemTime::now(),
                    );
                }
                None
            }
            SessionMoveReport::Ended {
                is_cancelled,
                move_result,
            } => {
                if is_cancelled.load(Ordering::SeqCst) {
                    return None;
                }
                let Some(PendingMove::Joining {
                    session_id,
                    held_ending,
                    ..
                }) = self.pending_move.take()
                else {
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
                    Err(failure_text) => {
                        client.post_core_notification(
                            NotificationSeverity::Warning,
                            &format!("could not move to session {session_id}: {failure_text}"),
                            NonZeroU32::MIN,
                            SystemTime::now(),
                        );
                        held_ending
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

impl Drop for SessionMover {
    fn drop(&mut self) {
        self.cancel_move();
    }
}
