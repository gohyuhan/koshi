//! Starting the router again when it ends while a session runs.
//!
//! Each session server runs one thread, `koshi-router-watch`. The thread waits
//! for the end of the router process that `router.json` names. The system
//! reports that end, and the thread runs no timer while the router runs. A
//! router that restarts into another program file through `exec` keeps its
//! process, and does not end.
//!
//! When the router ends:
//!
//! 1. While a `koshi update` restarts the servers, the thread waits for that
//!    update.
//! 2. The thread takes the lock of the [`RouterEndLog`]. One session at a time
//!    goes on.
//! 3. When a router listens by then, the thread watches that router.
//! 4. The thread counts the end. While fewer than
//!    [`MAX_ROUTER_END_COUNT`](koshi_link::router_ends::MAX_ROUTER_END_COUNT)
//!    ends count, it starts a router through
//!    [`start_router_through_helper`]. A router that does not start counts as
//!    one more end.
//! 5. At that number, it starts none. It writes a line to the log at warn
//!    level, posts one notification in its session, and waits for a router
//!    that something else starts.
//!
//! A router that ends on purpose removes `router.json`. The thread then waits
//! [`RESTART_WINDOW_DURATION`] for the router that follows it, and goes on
//! from step 2 when none comes. A session that finds no `router.json` when it
//! starts waits for one.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::ids::SessionId;
use koshi_core::notification::NotificationSeverity;
use koshi_host::process_tree::{find_process_record, wait_for_process_end};
use koshi_ipc::endpoint::{EndpointFile, RESTART_WINDOW_DURATION};
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::router::resolve_router_endpoint_path;
use koshi_link::config_watch::{ConfigFileWatch, WatchedConfigFiles};
use koshi_link::router_client::{
    is_router_listening, is_router_running, start_router_through_helper, wait_for_router_restart,
};
use koshi_link::router_ends::RouterEndLog;
use koshi_runtime::runtime::event::RuntimeEvent;

#[cfg(test)]
mod tests;

/// How often a router is read again while its process and its socket do not
/// agree on whether it runs.
const UNSETTLED_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(50);

/// The notification of a session that starts no router after the third end.
const ROUTER_STOPPED_TEXT: &str =
    "the koshi router ended 3 times in 5 minutes, so koshi does not start it again. Other \
     machines cannot connect. Run `koshi doctor` to see why, or `koshi list-sessions` to start it";

/// Start the thread `koshi-router-watch` for the session `session_id`, as the
/// [module documentation](self) states. The thread ends with the process.
/// Notifications go to `runtime_event_sender`.
///
/// # Errors
/// The error of a thread that could not be started.
pub(crate) fn start_router_watch(
    runtime_directory: &Path,
    session_id: SessionId,
    runtime_event_sender: Sender<RuntimeEvent>,
) -> io::Result<()> {
    let runtime_directory = runtime_directory.to_path_buf();
    thread::Builder::new()
        .name("koshi-router-watch".to_string())
        .spawn(move || {
            let post_warning = |warning_text: &str| {
                tracing::warn!("{warning_text}");
                let _ = runtime_event_sender.send(RuntimeEvent::PostSessionNotification {
                    session_id,
                    severity: NotificationSeverity::Warning,
                    text: warning_text.to_string(),
                });
            };
            if let Err(watch_error) = run_router_watch(
                &runtime_directory,
                || start_router_through_helper(&runtime_directory),
                post_warning,
            ) {
                tracing::warn!(
                    %watch_error,
                    "the router is no longer watched; this session does not start it again"
                );
            }
        })?;
    Ok(())
}

/// Watch the router of `runtime_directory`, as the
/// [module documentation](self) states. `start_next_router` starts a router
/// and returns once it answers. `post_warning` tells the people in the session.
/// Never returns `Ok`.
///
/// # Errors
/// The error of an end of the router that the system does not report, and of a
/// watch on `router.json` that could not start.
fn run_router_watch(
    runtime_directory: &Path,
    mut start_next_router: impl FnMut() -> io::Result<()>,
    mut post_warning: impl FnMut(&str),
) -> io::Result<()> {
    let mut last_router_token = None;
    loop {
        let ended_router_token = wait_for_router_end(runtime_directory, &mut last_router_token)?;
        let warning_text = match start_router_after_end(
            runtime_directory,
            ended_router_token.as_ref(),
            &mut start_next_router,
        ) {
            Ok(true) => continue,
            Ok(false) => ROUTER_STOPPED_TEXT.to_string(),
            Err(log_error) => format!(
                "the koshi router ended, and koshi cannot start it again: {log_error}. Other \
                 machines cannot connect. Run `koshi list-sessions` to start it"
            ),
        };
        post_warning(&warning_text);
        wait_for_another_router(runtime_directory, ended_router_token)?;
    }
}

/// Block until the router of `runtime_directory` ended and no other one took
/// its place. Gives the connection token of the router that ended, or `None`
/// for a router that removed its endpoint file.
///
/// `last_router_token` is the token of the last router this session saw, and
/// is set to each router it sees. With `None` in it, a missing endpoint file
/// is waited for with no limit.
///
/// A router whose process runs while nothing listens at its address, or the
/// other way round, is read again every [`UNSETTLED_POLL_INTERVAL_DURATION`],
/// for at most [`RESTART_WINDOW_DURATION`]. A process that still runs then and
/// does not listen counts as a router that ended.
///
/// # Errors
/// As [`run_router_watch`] states.
pub(crate) fn wait_for_router_end(
    runtime_directory: &Path,
    last_router_token: &mut Option<ConnectionToken>,
) -> io::Result<Option<ConnectionToken>> {
    let router_endpoint_path = resolve_router_endpoint_path(runtime_directory);
    let mut unsettled_deadline = None;
    loop {
        let router_endpoint = match EndpointFile::load_from_path(&router_endpoint_path) {
            Ok(router_endpoint) => router_endpoint,
            Err(IpcError::EndpointFileMissing { .. }) => {
                let Some(last_router_token) = last_router_token.as_ref() else {
                    wait_for_another_router(runtime_directory, None)?;
                    continue;
                };
                let restart_deadline = Instant::now() + RESTART_WINDOW_DURATION;
                if wait_for_router_restart(
                    runtime_directory,
                    last_router_token,
                    restart_deadline,
                    None,
                ) {
                    continue;
                }
                return Ok(None);
            }
            Err(endpoint_error) => {
                tracing::warn!(%endpoint_error, "the router endpoint file cannot be read");
                wait_for_another_router(runtime_directory, None)?;
                continue;
            }
        };
        let router_token = router_endpoint.connection_token.clone();
        *last_router_token = Some(router_token.clone());
        let router_record = find_process_record(router_endpoint.process_id);
        match (router_record, is_router_listening(&router_endpoint)) {
            (Some(router_record), true) => {
                unsettled_deadline = None;
                wait_for_process_end(router_record.process_id, router_record.started_at)?;
                continue;
            }
            (None, false) => {}
            // A router between two process images, and one that is ending, have
            // a process and do not listen. A router that wrote no endpoint file
            // yet listens beside the file of the one before it.
            (router_record, _) => {
                let unsettled_deadline = *unsettled_deadline
                    .get_or_insert_with(|| Instant::now() + RESTART_WINDOW_DURATION);
                if Instant::now() < unsettled_deadline {
                    thread::sleep(UNSETTLED_POLL_INTERVAL_DURATION);
                    continue;
                }
                if router_record.is_none() {
                    return Err(io::Error::other(format!(
                        "the router process {} cannot be read",
                        router_endpoint.process_id
                    )));
                }
            }
        }
        if !wait_for_router_restart(runtime_directory, &router_token, Instant::now(), None) {
            return Ok(Some(router_token));
        }
    }
}

/// Start a router in the place of the one that ended, as steps 2 to 5 of the
/// [module documentation](self) state. `ended_router_token` is what
/// [`wait_for_router_end`] gave. `Ok(true)` when a router runs, and
/// `Ok(false)` when no session starts it again.
///
/// # Errors
/// The error of a [`RouterEndLog`] that could not be locked, read or written.
pub(crate) fn start_router_after_end(
    runtime_directory: &Path,
    ended_router_token: Option<&ConnectionToken>,
    start_next_router: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    let mut router_end_log = RouterEndLog::lock(runtime_directory)?;
    if is_router_running(runtime_directory) {
        return Ok(true);
    }
    let mut counted_router_token = ended_router_token;
    while router_end_log.count_router_end(counted_router_token, SystemTime::now())? {
        match start_next_router() {
            Ok(()) => {
                tracing::warn!("the router ended; this session started it again");
                return Ok(true);
            }
            Err(start_error) => {
                tracing::warn!(%start_error, "the router ended, and did not start again");
                counted_router_token = None;
            }
        }
    }
    Ok(false)
}

/// Block until the endpoint file of `runtime_directory` can be read and holds
/// another token than `known_router_token`. With `None`, any token ends the
/// wait. The system reports each change of the file.
///
/// # Errors
/// The error of a watch thread that could not be started, and
/// `the watch on router.json ended` when that thread ended early.
fn wait_for_another_router(
    runtime_directory: &Path,
    known_router_token: Option<ConnectionToken>,
) -> io::Result<()> {
    let (router_sender, router_receiver) = mpsc::channel();
    let _router_endpoint_watch = ConfigFileWatch::start(RouterEndpointWatch {
        router_endpoint_path: resolve_router_endpoint_path(runtime_directory),
        known_router_token,
        router_sender,
    })?;
    router_receiver
        .recv()
        .map_err(|_| io::Error::other("the watch on router.json ended"))
}

/// The `router.json` that [`wait_for_another_router`] waits on.
struct RouterEndpointWatch {
    /// The path of `router.json`.
    router_endpoint_path: PathBuf,
    /// The token that does not end the wait.
    known_router_token: Option<ConnectionToken>,
    /// Gets one message when the file holds another token.
    router_sender: Sender<()>,
}

impl WatchedConfigFiles for RouterEndpointWatch {
    fn list_watched_file_paths(&self) -> Vec<PathBuf> {
        vec![self.router_endpoint_path.clone()]
    }

    /// Read `router.json`. A file with another token than the known one sends
    /// the message and ends the watch.
    fn reload_config_files(&mut self, watch_failure_texts: Vec<String>) -> bool {
        for watch_failure_text in watch_failure_texts {
            tracing::warn!("{watch_failure_text}");
        }
        let Ok(router_endpoint) = EndpointFile::load_from_path(&self.router_endpoint_path) else {
            return true;
        };
        if self.known_router_token.as_ref() == Some(&router_endpoint.connection_token) {
            return true;
        }
        let _ = self.router_sender.send(());
        false
    }
}
