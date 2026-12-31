//! The per-session server process: it owns one session's panes and PTYs and
//! answers that session's control socket.
//!
//! It runs with no terminal of its own. Startup reads `koshi.kdl`, installs
//! this session's log subscriber, builds the server, seeds the session under
//! the id and name it was started with, binds the control socket, and prints
//! one JSON line saying where that socket is — the only thing this process ever
//! writes to standard output. Then it serves the runtime inbox and each pane's
//! output queue — applying each event, giving each pane with output its turn,
//! timing renders, and handing every attached client its frame — until the last
//! pane's child exits, or a quit is requested — `koshi kill-session`, or the
//! last client leaving under `auto-close-session` — and no client is still
//! expected back from an image swap, and tears down.
//!
//! Startup fails, and every pane is ended first, when:
//!
//! - the session's first shell cannot be started;
//! - the control socket cannot be bound;
//! - a first run cannot print that line.
//!
//! A resume run whose program path cannot be resolved releases every pane the
//! previous image left, and fails.
//!
//! Where that control socket is bound depends on who may reach it: this user's
//! private runtime directory on its own, or the machine-wide shared directory
//! when `koshi.kdl`'s `allow-other-users` is on or `--allow-other-users` forces
//! it on for this session.
//!
//! ## Replacing its own image
//!
//! A restart request accepted over the control socket ends the serve loop into
//! the swap. So does a connection whose check of the program file finds
//! another koshi version there: the check queues the restart on the runtime
//! inbox. The swap holds every pane's reader still, tells every attached
//! client to come back, writes the session's whole state to the resume file
//! beside the endpoint file, withdraws the control socket, and replaces this
//! process's image with the binary on disk. On Unix that is `execvp`, which
//! keeps the process id and every pane's terminal descriptor; on Windows it
//! starts the new image and ends, and the panes live in a helper process that
//! outlives both. The new image is started with `--resume`, takes every pane
//! back, rebuilds the session from the carried state, binds a fresh socket, and
//! deletes the file — and deletes it just the same when it cannot come up at
//! all. A new image that never starts leaves the file behind, and the router
//! removes it once it is older than
//! [`koshi_ipc::endpoint::RESTART_WINDOW_DURATION`].
//!
//! Nothing irreversible happens before the panes are held still. A swap that
//! cannot start leaves the session serving in this process with every pane and
//! every reader running. If the session then cannot be reached on a control
//! socket, every pane is ended and the session ends. The program file check
//! asks for the restart again once
//! [`RESTART_RETRY_INTERVAL_DURATION`](koshi_runtime::executable_watch::RESTART_RETRY_INTERVAL_DURATION)
//! has passed.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use koshi_config::layer::merge_server;
use koshi_config::layer::{ConfigFileReading, PartialKoshiConfig};
#[cfg(unix)]
use koshi_config::types::ServerConfig;
use koshi_core::geometry::Size;
use koshi_core::ids::{PaneId, SessionId};
use koshi_core::notification::NotificationSeverity;
use koshi_core::process::{ExitStatus, KillPolicy, PtySize};
#[cfg(unix)]
use koshi_host::viewer_tools::refresh_viewer_tool_directory;
use koshi_ipc::endpoint::{
    remove_viewer_tool_directories, resolve_resume_file_path, wait_for_update_lock_release,
    RESTART_WINDOW_DURATION,
};
#[cfg(unix)]
use koshi_ipc::endpoint::{
    resolve_legacy_clipboard_tool_directory_path, resolve_viewer_tool_directory_path,
};
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::router::{SessionServerReady, SessionServerStartDetails, ROUTER_PROTOCOL_VERSION};
use koshi_observability::logging::recent_events::RecentEventRing;
use koshi_observability::logging::{
    delete_stale_session_log_files, initialize_tracing, LogFileOwner,
};
use koshi_pty::backend::state::{PtyBackend, PtySink};
use koshi_runtime::executable_watch::{read_first_output_line, ExecutableWatch, OutputLineError};
use koshi_runtime::ipc_server::{ImageReplacement, IpcServer};
use koshi_runtime::resume::{
    self, ResumeBody, ResumeHeader, RESUME_FORMAT, RESUME_FORMAT_MIN,
    SESSION_NOT_RESTORED_NOTICE_BYTES, SESSION_NOT_RESTORED_NOTIFICATION_TEXT,
};
use koshi_runtime::runtime::driver::DispatchPassOutcome;
use koshi_runtime::runtime::event::{RuntimeEvent, SessionEnding};
use koshi_runtime::runtime::pty_inbox::InboxSink;
use koshi_runtime::server::{
    can_carry_panes, is_binary_runnable, RestartCheck, RestartRefusal, Server,
};
use koshi_storage::error::StorageError;
use serde::{Deserialize, Serialize};

use koshi_link::config::{
    load_app_config_file, LoadedAppConfig, LoadedProfile, APP_CONFIG_FILE_NAME,
};
use koshi_link::config_watch::{list_new_config_warnings, ConfigFileWatch, WatchedConfigFiles};
use koshi_link::error::CliError;
use koshi_link::router_client::RUNTIME_DIRECTORY_FLAG;

#[cfg(unix)]
use crate::process::{list_child_process_ids, wait_for_child_exit};
use crate::router::LOGIN_ENVIRONMENT_TIME_LIMIT_DURATION;
use crate::router_watch::start_router_watch;
#[cfg(unix)]
use crate::runtime_file_keeper::RuntimeFileKeeper;
#[cfg(unix)]
use koshi_ipc::endpoint::{EndpointFile, ServerProgramFile};
#[cfg(unix)]
use koshi_ipc::forward_stream::set_descriptor_close_on_exec;
#[cfg(unix)]
use koshi_pty::kill::PtyChildKillControl;
#[cfg(unix)]
use koshi_pty::portable::{find_terminal_master_name, PortablePtyBackend};

#[cfg(windows)]
use koshi_ipc::supervisor::compute_supervisor_socket_address;
#[cfg(windows)]
use koshi_pty::supervisor::SupervisorPtyBackend;

#[cfg(test)]
mod tests;

/// The size the session's first pane starts at: 80 columns by 24 rows. The
/// first attach resizes it.
const STARTING_VIEWPORT: Size = Size {
    column_count: 80,
    row_count: 24,
};

/// The subcommand `koshi` runs one session server under. The arguments after
/// it are the session id, the session name, [`RUNTIME_DIRECTORY_FLAG`] with the
/// directory the session serves, `--profile` when the create named a profile,
/// and `--allow-other-users` when the create asked for the other users of this
/// machine. The router starts a new session under it, and a session server
/// replacing its own image starts the new one under it.
pub const SESSION_SERVER_SUBCOMMAND: &str = "serve-session";

/// The flag telling a session server to let the other users of this machine
/// reach the session, whatever its `koshi.kdl` says. A session server
/// replacing its own image passes it on to the new image.
pub(crate) const ALLOW_OTHER_USERS_FLAG: &str = "--allow-other-users";

/// The flag telling a session server to read one
/// [`SessionServerStartDetails`] line from its standard input before it starts.
pub const START_DETAILS_STDIN_FLAG: &str = "--start-details-stdin";

/// The subcommand a session server runs the newly installed binary under to
/// read which resume-file formats it can take back. It prints one JSON line and
/// exits.
pub const RESUME_SUPPORT_SUBCOMMAND: &str = "resume-support";

/// The flag carrying the carried state to the image replacing this one. The
/// file it names is read once and then removed.
const RESUME_FLAG: &str = "--resume";

/// The flag carrying the secret of the link to the process holding this
/// session's panes. Windows only: on Unix the panes are the session server's
/// own children and there is no link.
const SUPERVISOR_TOKEN_FLAG: &str = "--supervisor-token";

/// The flag carrying the process id of the process holding this session's
/// panes. That id is part of the link's address. Passed on beside
/// [`SUPERVISOR_TOKEN_FLAG`] to the image replacing this one; Windows only.
const SUPERVISOR_PID_FLAG: &str = "--supervisor-pid";

/// The part of the grace window after [`RESTART_WINDOW_DURATION`], how long a
/// client waits for the router once the update lock is free, before it starts
/// `koshi join` again: 30 seconds.
const RECONNECT_GRACE_DURATION: Duration = Duration::from_secs(30);

/// The grace window: how long the session keeps the records of the clients
/// that came across an image swap and have not attached again,
/// [`RESTART_WINDOW_DURATION`] plus [`RECONNECT_GRACE_DURATION`], 60 seconds.
/// The window starts when the session comes back, or when the update lock in
/// the runtime directory is released, whichever comes last. A record nobody
/// claims when the window closes is detached.
const UNCLAIMED_CLIENT_GRACE_WINDOW_DURATION: Duration =
    RESTART_WINDOW_DURATION.saturating_add(RECONNECT_GRACE_DURATION);

/// How long the newly installed binary has to say which resume formats it
/// reads: 5 seconds. One that has not answered by then is refused.
const RESUME_SUPPORT_WAIT_DURATION: Duration = Duration::from_secs(5);

/// How long a session server waits for the process holding its panes to start
/// listening.
#[cfg(windows)]
const SUPERVISOR_LINK_WAIT_DURATION: Duration = Duration::from_secs(10);

/// How long the wait for the process holding the panes pauses between attempts.
#[cfg(windows)]
const SUPERVISOR_LINK_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(50);

/// How long a swap waits for every told client to send its `Leaving` request.
/// What a client still attached sends after it passes is refused.
const CLIENTS_LEFT_WAIT_DURATION: Duration = Duration::from_secs(1);

/// How long a swap waits, once it refuses requests, for every answer it gave
/// to be written and for every `Prepared` request's `Commit` to be refused.
const UNANSWERED_REQUESTS_WAIT_DURATION: Duration = Duration::from_secs(1);

/// The directory listing every descriptor this process holds open, one entry
/// per descriptor number.
#[cfg(target_os = "linux")]
const OPEN_FILE_DESCRIPTOR_DIRECTORY: &str = "/proc/self/fd";

/// The directory listing every descriptor this process holds open, one entry
/// per descriptor number.
#[cfg(all(unix, not(target_os = "linux")))]
const OPEN_FILE_DESCRIPTOR_DIRECTORY: &str = "/dev/fd";

/// The backend this session server drives its panes through.
///
/// On Unix every pane is this process's own child on this process's own
/// backend, and `execvp` keeps the process id: the children keep their parent
/// and their terminals across a swap. On Windows the panes live in a helper
/// process, and this backend is the link to it.
///
/// The swap reaches `pause_readers`, `resume_readers`, `flush_writers` and
/// `list_carried_panes` through this concrete type, which the session server
/// keeps beside the `Arc<dyn PtyBackend>` the server holds.
#[cfg(unix)]
type PtyOwner = PortablePtyBackend;

/// The backend this session server drives its panes through. See the Unix
/// definition.
#[cfg(windows)]
type PtyOwner = SupervisorPtyBackend;

/// The one line `koshi resume-support` prints: which resume-file formats that
/// build takes back.
///
/// A session server asks the binary at its program path this before it does
/// anything it cannot undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeSupport {
    /// The oldest resume-file format this build reads.
    pub minimum_resume_format: u32,
    /// The newest resume-file format this build reads.
    pub maximum_resume_format: u32,
}

impl ResumeSupport {
    /// What this build reads.
    #[must_use]
    pub fn from_current_build() -> ResumeSupport {
        ResumeSupport {
            minimum_resume_format: RESUME_FORMAT_MIN,
            maximum_resume_format: RESUME_FORMAT,
        }
    }
}

/// What this session server was started with: the identity the router gave it,
/// where it serves, and how the image that replaces it is started.
///
/// Every argument here is passed on to that image: the resumed session comes
/// up under the same id and name, in the same directory, under the same
/// `--allow-other-users` flag. No profile is passed on; the carried state
/// holds the tabs and panes.
struct SessionStart {
    /// The directory this session serves in.
    runtime_directory: PathBuf,
    /// The session's id, which the router picked.
    session_id: SessionId,
    /// The session's display name, which the router generated.
    session_name: String,
    /// Whether `--allow-other-users` was on this process's command line. It
    /// forces the socket's reach on whatever `koshi.kdl` says, and is passed
    /// on to the image replacing this one. With the flag off, the rebound
    /// socket takes the reach `koshi.kdl` holds at that moment.
    is_other_user_access_allowed: bool,
    /// The watch of the program file this process started from, made when the
    /// process started. A swap runs the binary at its path, and the control
    /// socket checks that file on each connection.
    executable_watch: Arc<ExecutableWatch>,
    /// The directory holding `koshi.kdl` and the profiles this session reads,
    /// or `None` when the machine has none and the session runs on the
    /// built-in config.
    config_directory: Option<PathBuf>,
    /// The secret the link to the process holding the panes presents at Hello.
    /// `None` on Unix, where the panes are this process's own children.
    supervisor_token: Option<ConnectionToken>,
    /// The process id of that same process, which its link address is derived
    /// from. `None` on Unix, and set together with `supervisor_token` on
    /// Windows.
    supervisor_process_id: Option<u32>,
}

/// Why the serve loop ended.
#[derive(Debug, PartialEq, Eq)]
enum ServeOutcome {
    /// The session is over, on the terms [`run_session_serve_loop`] states.
    Ended,
    /// A restart is due: a request was accepted over the control socket, or
    /// the program file check queued one. This process replaces its own image.
    Restart,
}

/// Run one session to its end: seed it under `session_id` and `session_name`,
/// serve its control socket inside `runtime_directory`, report readiness on standard
/// output, then loop until the session ends.
///
/// A session that ends in this process ends every pane. On Windows it also
/// sends `Shutdown` to the process holding the panes. This happens when:
///
/// - the serve loop ends;
/// - a swap fails, and the session cannot be put back;
/// - the session's first shell cannot be started;
/// - the control socket cannot be bound at the start;
/// - a first run cannot print the ready line.
///
/// A resume run whose program path cannot be resolved releases every pane the
/// previous image left, and deletes the resume file. A session that moved to a
/// new image ends nothing.
///
/// On Linux and macOS, the session fills its folder of stand-in viewer tools
/// before its first pane starts: one link to the koshi program for each
/// viewer tool, and for each clipboard tool installed on
/// this process's `PATH`. A session that ends in this process removes that
/// folder, in each case listed above and on a resume run whose program path
/// cannot be resolved. A session that moved to a new image keeps it.
///
/// On Linux and macOS, from the moment the session serves its control socket
/// until the socket stops, the session holds a shared `flock` on each folder
/// that holds one of its runtime files, and every hour sets the access time of
/// its endpoint file, program file, socket file, and folder of stand-in
/// viewer tools with every link in it, to 30 days after the clock. A swap
/// that does not happen sets them again, with the socket the session serves
/// after it.
///
/// The ready line is printed only once the session is seeded and the socket is
/// bound. Any failure before that returns `Err` having printed nothing: a
/// caller reading standard output sees end of stream.
///
/// `loaded_profile` is the profile the session opens its tabs and panes from,
/// as the caller read it at this process's start. `None`, a profile that gives
/// no template, and a profile that will not launch each open one shell
/// instead. A profile that gives no template is written to the session log at
/// warn level, as
/// [`resolve_profile_template`](koshi_link::config::resolve_profile_template)
/// states, after the `logging started` line.
///
/// `should_allow_other_users_override` is the `--allow-other-users` flag the router
/// passes on: `Some(true)` serves the other users of this machine whatever
/// `koshi.kdl` says, and `None` leaves that answer to the file. On Windows both
/// have no effect.
///
/// `resume_file_path` is the `--resume` flag the image being replaced passes on: the
/// carried state this session comes up from instead of being seeded. A resume
/// run reads no profile. The file is deleted once the session serves its
/// control socket, or once starting the session has failed. While it exists,
/// the router and the CLI read this session as restarting through
/// [`is_replacing_its_image`](koshi_ipc::endpoint::is_replacing_its_image),
/// and the router leaves this session's advertisement in place.
/// `supervisor_token` and `supervisor_process_id` are the
/// `--supervisor-token` and `--supervisor-pid` flags that go with it on
/// Windows, naming the secret the link to the process holding the panes
/// presents and the process id its address is derived from.
///
/// `start_details` is what the router said about a start from another machine.
/// The session keeps its start record, and a login shell that gave no
/// environment is named in a `Warning` notification. `None` is every other
/// start.
///
/// `config_migration_error` is the failure of the config migration that ran
/// before this call, or `None` when it did not fail. A failure is written to the
/// session log at warn level, after the `logging started` line.
///
/// Every start, a first run and a resume run alike, then deletes the log files
/// of old sessions, as [`delete_stale_session_log_files`] states, whether or
/// not logging is on. The first file or directory that
/// cannot be read or deleted is written to the session log at warn level, and
/// the session starts.
///
/// `loaded_app_config` is the `koshi.kdl` the caller read at this process's
/// start. The session starts on its layer: its log settings, its first panes,
/// and the reach of its first control socket. Each warning the read produced
/// is written to the session log at warn level and, once the session serves,
/// posted as a `Warning` to the session's notification queue. `config_directory` holds
/// the profiles the session reads and the `koshi.kdl` it reads again: at every
/// in-process rebuild, for `allow-other-users` at each connection and each
/// request on a shared socket, and each time the file changes
/// (`start_session_config_watch`). `None` runs the session on the built-in
/// config.
#[allow(clippy::too_many_arguments)]
pub fn run_session_server(
    runtime_directory: &Path,
    config_directory: Option<&Path>,
    loaded_app_config: LoadedAppConfig,
    session_id: SessionId,
    session_name: String,
    loaded_profile: Option<LoadedProfile>,
    should_allow_other_users_override: Option<bool>,
    resume_file_path: Option<&Path>,
    supervisor_token: Option<&ConnectionToken>,
    supervisor_process_id: Option<u32>,
    config_migration_error: Option<&CliError>,
    start_details: Option<SessionServerStartDetails>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (app_config_reading, _, config_warnings) = loaded_app_config.into_app_config_reading();
    let app_config_layer = app_config_reading.clone().resolve_running_layer(None);
    let logging_parameters = koshi_link::config::build_logging_parameters(
        app_config_layer.as_ref(),
        LogFileOwner::Session { session_id },
    );
    let (log_level, log_format) = (logging_parameters.log_level, logging_parameters.log_format);
    let _ = initialize_tracing(logging_parameters);
    // The first line written: it names the level and format the session runs
    // under.
    tracing::info!(
        session_id = %session_id,
        level = ?log_level,
        format = ?log_format,
        "logging started"
    );
    if let Some(config_migration_error) = config_migration_error {
        tracing::warn!(
            %config_migration_error,
            "the config files could not be migrated; the session starts with them as they are"
        );
    }
    for config_warning in &config_warnings {
        tracing::warn!("{config_warning}");
    }
    if let Err(session_log_delete_error) = delete_stale_session_log_files(session_id) {
        tracing::warn!(
            %session_log_delete_error,
            "old session log files could not all be deleted; the session starts"
        );
    }

    // This session's server. On Unix, each pane's PTY reader thread queues
    // its output on the pane's output queue, and waits while that queue is
    // full. On Windows, the one thread reading the link to the process holding
    // the panes queues every pane's output, and never waits.
    let (runtime_event_sender, runtime_event_receiver) = mpsc::channel::<RuntimeEvent>();
    #[cfg(unix)]
    let pty_sink: Arc<dyn PtySink> =
        Arc::new(InboxSink::from_event_sender(runtime_event_sender.clone()));
    #[cfg(windows)]
    let pty_sink: Arc<dyn PtySink> = Arc::new(InboxSink::from_event_sender_without_queue_wait(
        runtime_event_sender.clone(),
    ));

    let program_path = match koshi_host::program_path::resolve_program_path() {
        Ok(program_path) => program_path,
        // On a resume run, every pane the previous image left is released and
        // the resume file is deleted.
        Err(program_path_error) => {
            if let Some(resume_file_path) = resume_file_path {
                release_panes_without_header(
                    runtime_directory,
                    session_id,
                    supervisor_token,
                    supervisor_process_id,
                    Arc::clone(&pty_sink),
                );
                let _ = std::fs::remove_file(resume_file_path);
                remove_session_viewer_tools(runtime_directory, session_id);
            }
            return Err(program_path_error.into());
        }
    };
    let mut session_start = SessionStart {
        runtime_directory: runtime_directory.to_path_buf(),
        session_id,
        session_name: session_name.clone(),
        is_other_user_access_allowed: should_allow_other_users_override == Some(true),
        executable_watch: Arc::new(ExecutableWatch::from_executable_path(
            program_path,
            env!("CARGO_PKG_VERSION"),
        )),
        config_directory: config_directory.map(Path::to_path_buf),
        supervisor_token: supervisor_token.cloned(),
        supervisor_process_id,
    };
    // The stand-in viewer tools are in place before the first pane starts.
    #[cfg(unix)]
    migrate_legacy_clipboard_tool_directory(runtime_directory, session_id);
    #[cfg(unix)]
    refresh_session_viewer_tools(
        &resolve_viewer_tool_directory_path(runtime_directory, session_id),
        session_start.executable_watch.get_executable_path(),
        app_config_layer.as_ref(),
    );

    let built_session = match resume_file_path {
        Some(resume_file_path) => resume_from_file(
            resume_file_path,
            &mut session_start,
            app_config_layer.clone(),
            Arc::clone(&pty_sink),
            runtime_event_receiver,
            &runtime_event_sender,
        ),
        None => seed_initial_session(
            &mut session_start,
            loaded_profile,
            app_config_layer.clone(),
            Arc::clone(&pty_sink),
            runtime_event_receiver,
            &runtime_event_sender,
        ),
    };
    let started_session = built_session.and_then(|(mut session_server, pty_owner)| {
        let recent_event_ring = session_server.get_recent_event_ring();
        let ipc_server = match start_serving_session(
            &pty_owner,
            &session_start,
            app_config_layer.as_ref(),
            resume_file_path.is_some(),
            &runtime_event_sender,
            recent_event_ring,
            &mut std::io::stdout(),
        ) {
            Ok(ipc_server) => ipc_server,
            Err(start_error) => {
                session_server.remove_viewer_socket_paths();
                return Err(start_error);
            }
        };
        Ok((session_server, pty_owner, ipc_server))
    });
    // The resume file is deleted on every way out of the start above.
    if let Some(resume_file_path) = resume_file_path {
        let _ = std::fs::remove_file(resume_file_path);
    }
    let (mut session_server, pty_owner, mut ipc_server) = match started_session {
        Ok(started_session) => started_session,
        Err(start_error) => {
            remove_session_viewer_tools(runtime_directory, session_id);
            return Err(start_error);
        }
    };
    session_server.attach_runtime_inbox_sender(runtime_event_sender.clone());
    session_server.start_viewer_socket_listeners(
        runtime_directory,
        session_id,
        runtime_event_sender.clone(),
    );
    post_config_warnings(&mut session_server, session_id, &config_warnings);
    if let Some(start_details) = start_details {
        apply_start_details(&mut session_server, session_id, start_details);
    }
    let _config_file_watch = match start_session_config_watch(
        &session_start,
        app_config_reading,
        config_warnings,
        &runtime_event_sender,
    ) {
        Ok(config_file_watch) => config_file_watch,
        Err(watch_start_failure_text) => {
            tracing::warn!("{watch_start_failure_text}");
            post_config_warnings(&mut session_server, session_id, &[watch_start_failure_text]);
            None
        }
    };
    if let Err(watch_start_error) =
        start_router_watch(runtime_directory, session_id, runtime_event_sender.clone())
    {
        tracing::warn!(
            %watch_start_error,
            "the router is not watched; this session does not start it again"
        );
    }
    #[cfg(unix)]
    let mut runtime_file_keeper = start_session_file_keeper(&session_start, &ipc_server);

    loop {
        match run_session_serve_loop(&mut session_server) {
            ServeOutcome::Ended => break,
            ServeOutcome::Restart => match swap_session_image(
                session_server,
                ipc_server,
                &pty_owner,
                &session_start,
                &runtime_event_sender,
            ) {
                // The session runs in another process from here; this one ends
                // without touching a single pane.
                Ok(None) => return Ok(()),
                // The swap did not happen: the session goes back to the serve
                // loop in this process. A quit the swap applied ends it there,
                // on the terms `run_session_serve_loop` states. Its program
                // file watch tries the restart again.
                Ok(Some((restored_session_server, restored_ipc_server))) => {
                    let mut restored_session_server = restored_session_server;
                    restored_session_server
                        .attach_runtime_inbox_sender(runtime_event_sender.clone());
                    restored_session_server.start_viewer_socket_listeners(
                        runtime_directory,
                        session_id,
                        runtime_event_sender.clone(),
                    );
                    session_server = restored_session_server;
                    ipc_server = restored_ipc_server;
                    #[cfg(unix)]
                    {
                        runtime_file_keeper =
                            start_session_file_keeper(&session_start, &ipc_server);
                    }
                    session_start.executable_watch.schedule_restart_retry();
                }
                // The swap ran `end_every_pane` before it returned this
                // failure.
                Err(swap_error) => {
                    tracing::error!(
                        "the session could neither swap nor be put back; every pane is ended"
                    );
                    remove_session_viewer_tools(runtime_directory, session_id);
                    return Err(swap_error);
                }
            },
        }
    }

    // Every attached client is told the session ended before anything is torn
    // down. The call waits until each one holds that frame, for 1 second at
    // most.
    session_server.announce_quit();
    session_server.remove_viewer_socket_paths();

    // The socket stops before the panes are killed.
    #[cfg(unix)]
    drop(runtime_file_keeper);
    ipc_server.shutdown();
    session_server.shutdown();
    end_every_pane(&pty_owner);
    remove_session_viewer_tools(runtime_directory, session_id);
    Ok(())
}

/// Turn the folder `session-<uuid>.clipboard-tools` into the folder
/// `session-<uuid>.viewer-tools`, then put a symbolic link named
/// `session-<uuid>.clipboard-tools` beside it that points to the viewer tool
/// folder.
#[cfg(unix)]
fn migrate_legacy_clipboard_tool_directory(runtime_directory: &Path, session_id: SessionId) {
    let viewer_tool_directory = resolve_viewer_tool_directory_path(runtime_directory, session_id);
    let legacy_clipboard_tool_directory =
        resolve_legacy_clipboard_tool_directory_path(runtime_directory, session_id);
    match std::fs::symlink_metadata(&legacy_clipboard_tool_directory) {
        Ok(legacy_metadata) if legacy_metadata.is_dir() => {
            if !viewer_tool_directory.exists() {
                let _ = std::fs::rename(&legacy_clipboard_tool_directory, &viewer_tool_directory);
            }
            let _ = std::fs::remove_dir_all(&legacy_clipboard_tool_directory);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&legacy_clipboard_tool_directory);
        }
        Err(_) => {}
    }
    let _ = std::os::unix::fs::symlink(&viewer_tool_directory, &legacy_clipboard_tool_directory);
}

/// Make the folder of stand-in viewer tools at `viewer_tool_directory` hold
/// one link to `program_path` for each stand-in tool, as
/// [`refresh_viewer_tool_directory`] states. Clipboard tools hold a link while
/// `pane-clipboard-writes` in `app_config` allows writes.
///
/// A failure is logged at warn level, and the session runs with the links that
/// were made before it.
#[cfg(unix)]
fn refresh_session_viewer_tools(
    viewer_tool_directory: &Path,
    program_path: &Path,
    app_config: Option<&PartialKoshiConfig>,
) {
    let server_config = merge_server(
        ServerConfig::default(),
        app_config.cloned().into_iter().collect(),
    );
    if let Err(refresh_error) = refresh_viewer_tool_directory(
        viewer_tool_directory,
        program_path,
        std::env::var_os("PATH").as_deref(),
        server_config.pane_clipboard_writes.should_allow_writes,
    ) {
        tracing::warn!(%refresh_error, "the stand-in viewer tools could not be set up");
    }
}

/// The session's `koshi.kdl`, and the last reading of it.
struct SessionConfigFiles {
    /// The folder that holds `koshi.kdl`.
    config_directory: PathBuf,
    /// What the last read of `koshi.kdl` gave.
    last_app_config_reading: ConfigFileReading<PartialKoshiConfig>,
    /// The warnings of the last read, with the texts of the watches that
    /// could not be placed.
    last_config_warnings: Vec<String>,
    /// The folder of stand-in viewer tools of the session.
    #[cfg(unix)]
    viewer_tool_directory: PathBuf,
    /// The program file the stand-in viewer and clipboard tools link to.
    #[cfg(unix)]
    program_path: PathBuf,
    /// The session's event loop.
    runtime_event_sender: Sender<RuntimeEvent>,
}

impl WatchedConfigFiles for SessionConfigFiles {
    fn list_watched_file_paths(&self) -> Vec<PathBuf> {
        vec![self.config_directory.join(APP_CONFIG_FILE_NAME)]
    }

    /// Read `koshi.kdl` again. A read that differs from the last one, its
    /// warnings and `watch_failure_texts` included, goes to the event loop
    /// as one [`RuntimeEvent::AppConfigFileRead`] that carries the warnings
    /// the last read did not give. On Unix, a file that parsed refreshes the
    /// stand-in viewer tools with its settings, a file that is absent
    /// refreshes them with the built-in defaults, and a refused file keeps
    /// the tools it has ([`refresh_session_viewer_tools`]).
    fn reload_config_files(&mut self, watch_failure_texts: Vec<String>) -> bool {
        let (app_config_reading, _, mut config_warnings) =
            load_app_config_file(Some(&self.config_directory)).into_app_config_reading();
        config_warnings.extend(watch_failure_texts);
        if app_config_reading == self.last_app_config_reading
            && config_warnings == self.last_config_warnings
        {
            return true;
        }
        let new_config_warnings =
            list_new_config_warnings(&self.last_config_warnings, &config_warnings);
        #[cfg(unix)]
        match &app_config_reading {
            ConfigFileReading::Parsed(app_config_layer) => refresh_session_viewer_tools(
                &self.viewer_tool_directory,
                &self.program_path,
                Some(app_config_layer),
            ),
            ConfigFileReading::Absent => {
                refresh_session_viewer_tools(&self.viewer_tool_directory, &self.program_path, None)
            }
            ConfigFileReading::Refused => {}
        }
        self.last_app_config_reading = app_config_reading.clone();
        self.last_config_warnings = config_warnings;
        self.runtime_event_sender
            .send(RuntimeEvent::AppConfigFileRead {
                app_config_reading: Box::new(app_config_reading),
                new_config_warnings,
            })
            .is_ok()
    }
}

/// Start the watch of the `koshi.kdl` of `session_start`'s session, which
/// started on `startup_app_config_reading` and `startup_config_warnings`.
/// Each later read that differs goes to `runtime_event_sender`
/// ([`SessionConfigFiles`]). `Ok(None)` when the session has no config
/// directory.
///
/// # Errors
/// The text `could not start the config watch: <error>; config changes apply
/// at the next session start` when the watch thread cannot start.
fn start_session_config_watch(
    session_start: &SessionStart,
    startup_app_config_reading: ConfigFileReading<PartialKoshiConfig>,
    startup_config_warnings: Vec<String>,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<Option<ConfigFileWatch>, String> {
    let Some(config_directory) = session_start.config_directory.clone() else {
        return Ok(None);
    };
    ConfigFileWatch::start(SessionConfigFiles {
        config_directory,
        last_app_config_reading: startup_app_config_reading,
        last_config_warnings: startup_config_warnings,
        #[cfg(unix)]
        viewer_tool_directory: resolve_viewer_tool_directory_path(
            &session_start.runtime_directory,
            session_start.session_id,
        ),
        #[cfg(unix)]
        program_path: session_start
            .executable_watch
            .get_executable_path()
            .to_path_buf(),
        runtime_event_sender: runtime_event_sender.clone(),
    })
    .map(Some)
    .map_err(|watch_start_error| {
        format!(
            "could not start the config watch: {watch_start_error}; config changes apply at the \
             next session start"
        )
    })
}

/// Start the keeper of the runtime files of `session_start`'s session, as
/// [`RuntimeFileKeeper::start`] states: its endpoint file, its program file,
/// the socket file `ipc_server` serves on, and its folder of stand-in viewer
/// tools with every link in it.
#[cfg(unix)]
fn start_session_file_keeper(
    session_start: &SessionStart,
    ipc_server: &IpcServer,
) -> RuntimeFileKeeper {
    let runtime_directory = session_start.runtime_directory.as_path();
    let session_id = session_start.session_id;
    RuntimeFileKeeper::start(vec![
        EndpointFile::resolve_endpoint_file_path(runtime_directory, session_id),
        ServerProgramFile::resolve_session_program_file_path(runtime_directory, session_id),
        PathBuf::from(ipc_server.get_socket_address()),
        resolve_viewer_tool_directory_path(runtime_directory, session_id),
    ])
}

/// Remove the folder of stand-in viewer tools of the session `session_id` in
/// `runtime_directory`, with every link in it, and its old-name link
/// `session-<uuid>.clipboard-tools`. A folder or link that is not there, or
/// that cannot be removed, stays as it is.
fn remove_session_viewer_tools(runtime_directory: &Path, session_id: SessionId) {
    remove_viewer_tool_directories(runtime_directory, session_id);
}

/// Seed the one session this process serves, from `loaded_profile`.
///
/// No client is minted here: this process serves whoever attaches over the
/// control socket, and until one does the session holds none. A profile that
/// gives no template, as
/// [`resolve_profile_template`](koshi_link::config::resolve_profile_template)
/// states, and a profile that will not launch fall back to one shell.
///
/// # Errors
/// Returns the failure of panes that could not be opened. Returns the failure
/// of a shell that could not be started, after [`end_every_pane`] has ended
/// every pane.
fn seed_initial_session(
    session_start: &mut SessionStart,
    loaded_profile: Option<LoadedProfile>,
    app_config: Option<PartialKoshiConfig>,
    pty_sink: Arc<dyn PtySink>,
    runtime_event_receiver: Receiver<RuntimeEvent>,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, Arc<PtyOwner>), Box<dyn std::error::Error>> {
    let (mut session_server, pty_owner) = build_server_over_new_panes(
        session_start,
        app_config,
        pty_sink,
        runtime_event_receiver,
        runtime_event_sender,
    )?;

    let session_start_time = SystemTime::now();
    let profile_template_document =
        loaded_profile.and_then(koshi_link::config::resolve_profile_template);
    let is_profile_seeded = match profile_template_document {
        // The name is the router's, not a fresh one: the router registered this
        // session under it and a `koshi join <name>` resolves against it.
        Some(profile_template_document) => match session_server.bootstrap_profile(
            session_start.session_id,
            session_start.session_name.clone(),
            profile_template_document,
            STARTING_VIEWPORT,
            session_start_time,
        ) {
            Ok(()) => true,
            Err(profile_start_error) => {
                tracing::warn!(
                    %profile_start_error,
                    "profile could not launch; starting a single shell"
                );
                false
            }
        },
        None => false,
    };
    if !is_profile_seeded {
        if let Err(bootstrap_error) = session_server.bootstrap_session(
            session_start.session_id,
            session_start.session_name.clone(),
            STARTING_VIEWPORT,
            session_start_time,
        ) {
            session_server.remove_viewer_socket_paths();
            end_every_pane(&pty_owner);
            return Err(bootstrap_error.into());
        }
    }
    Ok((session_server, pty_owner))
}

/// Come up from the state the previous process image carried out.
///
/// Every pane the header names is taken back from a descriptor and a process
/// id, or from the helper process holding it, by [`build_from_carried_state`].
/// A header that does not read names no pane: every terminal this process
/// inherited is released by [`release_panes_without_header`], and one fresh
/// shell is seeded under the same id and name. Its screen receives
/// [`SESSION_NOT_RESTORED_NOTICE_BYTES`], and the session posts the `Error`
/// notification [`SESSION_NOT_RESTORED_NOTIFICATION_TEXT`].
///
/// The previous image let its panes go — on Unix by ending, on Windows by
/// dropping its link. [`resume_readers_and_rebuild`] is the other path: it
/// rebuilds the same state over panes that were never released.
///
/// # Errors
/// Returns the failure of fresh panes that could not be opened. Returns the
/// failure of a fresh shell that could not be started, after [`end_every_pane`]
/// has ended every pane.
fn resume_from_file(
    resume_file_path: &Path,
    session_start: &mut SessionStart,
    app_config: Option<PartialKoshiConfig>,
    pty_sink: Arc<dyn PtySink>,
    runtime_event_receiver: Receiver<RuntimeEvent>,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, Arc<PtyOwner>), Box<dyn std::error::Error>> {
    match resume::read_resume_header(resume_file_path) {
        Ok((resume_header, encoded_resume_body)) => {
            let resume_body =
                resume::read_resume_body(resume_header.resume_format, &encoded_resume_body);
            build_from_carried_state(
                &resume_header,
                resume_body,
                session_start,
                app_config,
                pty_sink,
                runtime_event_receiver,
                runtime_event_sender,
            )
        }
        Err(resume_read_error) => {
            tracing::error!(
                %resume_read_error,
                "the carried state names no pane that can be read; the session comes back with one shell"
            );
            release_panes_without_header(
                &session_start.runtime_directory,
                session_start.session_id,
                session_start.supervisor_token.as_ref(),
                session_start.supervisor_process_id,
                Arc::clone(&pty_sink),
            );
            seed_session_after_failed_restore(
                session_start,
                app_config,
                pty_sink,
                runtime_event_receiver,
                runtime_event_sender,
            )
        }
    }
}

/// Build the server and the panes the carried state names, as
/// [`resume_from_file`] hands them on.
///
/// Every pane the header names is taken back on its own by [`take_panes_back`].
/// On Unix, the PTY backend then waits on each child a body that reads names
/// as left running, and reaps it when it ends.
/// `resume_body` is what reading the carried body gave:
///
/// 1. A body that reads comes back through [`Server::resume`]: each pane taken
///    back keeps its tab, its split and, when the body carries it, its screen.
/// 2. A body that does not read comes back through
///    [`Server::restore_panes_without_layout`]: each pane taken back sits in a
///    tab of its own, in header order, on a blank screen.
/// 3. A session left holding no running pane either way — or a helper process
///    that cannot be reached — comes back under the same id and name with one
///    fresh shell. Its screen receives [`SESSION_NOT_RESTORED_NOTICE_BYTES`],
///    and the session posts the `Error` notification
///    [`SESSION_NOT_RESTORED_NOTIFICATION_TEXT`]. A session rebuilt with no
///    live pane starts a new event stream, unless the carried body contains a
///    quit request; that request remains active for returning clients.
///
/// Before → after: a header naming panes `A`, `B`, `C`, where `B`'s terminal
/// is no longer the one the header recorded → `A` and `C` come back in their
/// tabs and splits, and `B` closes as if its child had ended.
///
/// # Errors
/// Returns the failure of fresh panes that could not be opened. Returns the
/// failure of a fresh shell that could not be started, after [`end_every_pane`]
/// has ended every pane.
fn build_from_carried_state(
    resume_header: &ResumeHeader,
    resume_body: Result<ResumeBody, StorageError>,
    session_start: &mut SessionStart,
    app_config: Option<PartialKoshiConfig>,
    pty_sink: Arc<dyn PtySink>,
    runtime_event_receiver: Receiver<RuntimeEvent>,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, Arc<PtyOwner>), Box<dyn std::error::Error>> {
    // Either way the session comes back on the `koshi.kdl` that is on disk now.
    let (session_server, pty_owner) = match take_panes_back(
        resume_header,
        Arc::clone(&pty_sink),
        session_start,
    ) {
        Err(take_back_error) => {
            tracing::error!(
                %take_back_error,
                "the carried panes could not be reached; the session comes back with one shell"
            );
            seed_session_after_failed_restore(
                session_start,
                app_config,
                pty_sink,
                runtime_event_receiver,
                runtime_event_sender,
            )?
        }
        Ok((pty_owner, pty_size_by_pane_id, exit_status_by_pane_id)) => {
            #[cfg(unix)]
            if let Ok(resume_body) = &resume_body {
                pty_owner.watch_left_running_children(&resume_body.left_running_child_process_ids);
            }
            let pty_backend: Arc<dyn PtyBackend> = pty_owner.clone();
            let recovery_app_config = app_config.clone();
            let has_carried_quit = resume_body
                .as_ref()
                .is_ok_and(|resume_body| resume_body.carried_quit.is_some());
            let mut session_server = match resume_body {
                Ok(resume_body) => Server::resume(
                    pty_backend,
                    runtime_event_receiver,
                    Arc::default(),
                    app_config,
                    resume_body,
                    resume_header.resume_format,
                    pty_size_by_pane_id,
                    exit_status_by_pane_id,
                ),
                Err(resume_read_error) => {
                    tracing::error!(
                        %resume_read_error,
                        wrote = resume_header.resume_format,
                        reads_from = RESUME_FORMAT_MIN,
                        reads_to = RESUME_FORMAT,
                        "the carried layout could not be read; each pane comes back in a tab of its own"
                    );
                    let carried_pane_sizes: Vec<(PaneId, PtySize)> = resume_header
                        .carried_panes
                        .iter()
                        .filter_map(|carried_pane| {
                            pty_size_by_pane_id
                                .get(&carried_pane.pane_id)
                                .map(|pty_size| (carried_pane.pane_id, *pty_size))
                        })
                        .collect();
                    let mut session_server = Server::from_runtime_parts(
                        pty_backend,
                        runtime_event_receiver,
                        Arc::default(),
                    );
                    session_server.load_startup_config(app_config);
                    session_server.restore_panes_without_layout(
                        session_start.session_id,
                        session_start.session_name.clone(),
                        &carried_pane_sizes,
                        SystemTime::now(),
                    );
                    session_server
                }
            };
            if !session_server.has_active_panes() {
                tracing::error!("no carried pane came back; the session comes back with one shell");
            }
            if !session_server.has_active_panes() && !has_carried_quit {
                let recent_event_ring = Arc::clone(session_server.get_recent_event_ring());
                let runtime_event_receiver = session_server.into_inbox_receiver();
                let pty_backend: Arc<dyn PtyBackend> = pty_owner.clone();
                session_server = Server::from_runtime_parts(
                    pty_backend,
                    runtime_event_receiver,
                    recent_event_ring,
                );
                session_server.load_startup_config(recovery_app_config);
            }
            session_server.start_viewer_socket_listeners(
                &session_start.runtime_directory,
                session_start.session_id,
                runtime_event_sender.clone(),
            );
            if !session_server.has_active_panes() {
                if let Err(seed_error) =
                    seed_shell_after_failed_restore(&mut session_server, &pty_owner, session_start)
                {
                    session_server.remove_viewer_socket_paths();
                    return Err(seed_error);
                }
            }
            (session_server, pty_owner)
        }
    };
    start_reconnect_deadline(
        &session_start.runtime_directory,
        &session_server,
        UNCLAIMED_CLIENT_GRACE_WINDOW_DURATION,
        runtime_event_sender,
    );
    Ok((session_server, pty_owner))
}

/// Open the panes this session runs on.
///
/// On Unix they are this process's own children on its own backend. On Windows
/// they belong to a helper process this starts and outlive an image swap; the
/// secret its link presents and its process id are recorded on
/// `session_start`, and the image replacing this one reaches the same panes
/// through both.
///
/// The helper's address carries its process id: the helper started here binds
/// an address of its own, never one a helper this session is leaving behind
/// still holds.
///
/// # Errors
/// Returns the failure of a helper process that could not be started or could
/// not be reached, which the caller reports as the session failing to start.
fn open_session_panes(
    session_start: &mut SessionStart,
    pty_sink: Arc<dyn PtySink>,
) -> Result<Arc<PtyOwner>, Box<dyn std::error::Error>> {
    #[cfg(unix)]
    {
        let _ = session_start;
        Ok(Arc::new(PortablePtyBackend::with_pty_sink(pty_sink)))
    }
    #[cfg(windows)]
    {
        let supervisor_token = ConnectionToken::generate();
        let supervisor_process_id = crate::pty_supervisor::spawn_pty_supervisor(
            &session_start.runtime_directory,
            session_start.session_id,
            &supervisor_token,
        )?;
        let linked_pty_owner = link_to_supervisor(
            session_start.session_id,
            supervisor_process_id,
            &session_start.runtime_directory,
            &supervisor_token,
            pty_sink,
            &[],
        )?;
        session_start.supervisor_token = Some(supervisor_token);
        session_start.supervisor_process_id = Some(supervisor_process_id);
        Ok(linked_pty_owner)
    }
}

/// Open fresh panes and build the server driving them, on the `koshi.kdl` that
/// is on disk now.
///
/// The server holds no session yet: the caller seeds one. Two callers reach it
/// — a first run, and a resume that brings none of the carried panes back.
///
/// # Errors
/// Returns the failure of panes that could not be opened.
fn build_server_over_new_panes(
    session_start: &mut SessionStart,
    app_config: Option<PartialKoshiConfig>,
    pty_sink: Arc<dyn PtySink>,
    runtime_event_receiver: Receiver<RuntimeEvent>,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, Arc<PtyOwner>), Box<dyn std::error::Error>> {
    let pty_owner = open_session_panes(session_start, pty_sink)?;
    let pty_backend: Arc<dyn PtyBackend> = pty_owner.clone();
    let mut session_server =
        Server::from_runtime_parts(pty_backend, runtime_event_receiver, Arc::default());
    session_server.load_startup_config(app_config);
    session_server.start_viewer_socket_listeners(
        &session_start.runtime_directory,
        session_start.session_id,
        runtime_event_sender.clone(),
    );
    Ok((session_server, pty_owner))
}

/// Open fresh panes, build the server driving them, and seed one fresh shell
/// on it through [`seed_shell_after_failed_restore`].
///
/// # Errors
/// Returns the failure of panes that could not be opened. Returns the failure
/// of a shell that could not be started, after [`end_every_pane`] has ended
/// every pane.
fn seed_session_after_failed_restore(
    session_start: &mut SessionStart,
    app_config: Option<PartialKoshiConfig>,
    pty_sink: Arc<dyn PtySink>,
    runtime_event_receiver: Receiver<RuntimeEvent>,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, Arc<PtyOwner>), Box<dyn std::error::Error>> {
    let (mut session_server, pty_owner) = build_server_over_new_panes(
        session_start,
        app_config,
        pty_sink,
        runtime_event_receiver,
        runtime_event_sender,
    )?;
    if let Err(seed_error) =
        seed_shell_after_failed_restore(&mut session_server, &pty_owner, session_start)
    {
        session_server.remove_viewer_socket_paths();
        return Err(seed_error);
    }
    Ok((session_server, pty_owner))
}

/// Seed one fresh shell on `session_server` under the id and name the router
/// registered, and send [`SESSION_NOT_RESTORED_NOTICE_BYTES`] to its screen.
/// The session posts the `Error` notification
/// [`SESSION_NOT_RESTORED_NOTIFICATION_TEXT`]. A session `session_server` already
/// holds under that id is replaced. `pty_owner` is the backend `session_server`
/// drives.
///
/// # Errors
/// Returns the failure of a shell that could not be started, after
/// [`end_every_pane`] has ended every pane `pty_owner` holds.
fn seed_shell_after_failed_restore(
    session_server: &mut Server,
    pty_owner: &PtyOwner,
    session_start: &SessionStart,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Err(bootstrap_error) = session_server.bootstrap_session(
        session_start.session_id,
        session_start.session_name.clone(),
        STARTING_VIEWPORT,
        SystemTime::now(),
    ) {
        end_every_pane(pty_owner);
        return Err(bootstrap_error.into());
    }
    session_server.post_session_notification(
        session_start.session_id,
        NotificationSeverity::Error,
        SESSION_NOT_RESTORED_NOTIFICATION_TEXT,
        None,
        None,
    );
    let fresh_pane_ids: Vec<PaneId> = session_server
        .list_sessions()
        .get(&session_start.session_id)
        .into_iter()
        .flat_map(|session| session.panes.list_pane_records())
        .map(|pane_record| pane_record.get_pane_id())
        .collect();
    let notice_written_at = SystemTime::now();
    let notice_written_instant = Instant::now();
    for fresh_pane_id in fresh_pane_ids {
        session_server.handle_pty_output(
            fresh_pane_id,
            SESSION_NOT_RESTORED_NOTICE_BYTES,
            notice_written_at,
            notice_written_instant,
        );
    }
    Ok(())
}

/// The backend for panes taken back after an image swap, their terminal sizes,
/// and their exit statuses received during the Windows supervisor link.
type TakenBackPtyState = (
    Arc<PtyOwner>,
    HashMap<PaneId, PtySize>,
    HashMap<PaneId, ExitStatus>,
);

/// Take back every pane the resume header names that can be taken back, and
/// return the backend, live pane sizes, and exits received during the link.
///
/// Each pane's terminal descriptor crossed the swap open. Each pane is taken
/// back on its own from that descriptor and its child's process id by
/// [`take_one_pane_back`]. A pane that cannot be taken back has its terminal
/// master closed and its child ended by [`end_carried_child`]. Every other pane
/// is still taken back.
///
/// The panes [`find_conflicting_carried_pane_indexes`] names are none of them
/// taken back: each one's child is ended, and each descriptor they name is
/// closed once when it names a pseudoterminal master.
///
/// Every child this ends is reaped once it has exited, by
/// [`reap_ended_children`].
///
/// Before → after: a header naming `A(fd 7)`, `B(fd 9)`, `C(fd 7)` → `B` is
/// taken back, `A`'s and `C`'s children are ended and reaped, and descriptor 7
/// is closed.
///
/// Every path returns `Ok`.
#[cfg(unix)]
fn take_panes_back(
    resume_header: &ResumeHeader,
    pty_sink: Arc<dyn PtySink>,
    _session_start: &SessionStart,
) -> Result<TakenBackPtyState, Box<dyn std::error::Error>> {
    let conflicting_pane_indexes = find_conflicting_carried_pane_indexes(resume_header);
    let pty_owner = Arc::new(PortablePtyBackend::with_pty_sink(pty_sink));
    let mut pty_size_by_pane_id = HashMap::new();
    let mut closed_terminal_file_descriptors: HashSet<i32> = HashSet::new();
    let mut ended_process_ids: Vec<libc::pid_t> = Vec::new();
    for (pane_index, carried_pane) in resume_header.carried_panes.iter().enumerate() {
        if conflicting_pane_indexes.contains(&pane_index) {
            tracing::warn!(
                pane_id = %carried_pane.pane_id,
                "the carried state names this pane in conflict with another; it is not taken back"
            );
            if let Some(ended_process_id) = end_carried_child(carried_pane.process_id) {
                ended_process_ids.push(ended_process_id);
            }
            if carried_pane
                .terminal_fd
                .is_some_and(|terminal_file_descriptor| {
                    closed_terminal_file_descriptors.insert(terminal_file_descriptor)
                })
            {
                close_carried_terminal(carried_pane);
            }
            continue;
        }
        match take_one_pane_back(&pty_owner, carried_pane) {
            Ok(()) => {
                pty_size_by_pane_id.insert(carried_pane.pane_id, carried_pane.get_pty_size());
            }
            Err(take_back_error) => {
                tracing::warn!(
                    pane_id = %carried_pane.pane_id,
                    %take_back_error,
                    "a carried pane could not be taken back; it closes and the other panes come back"
                );
                if let Some(ended_process_id) = end_carried_child(carried_pane.process_id) {
                    ended_process_ids.push(ended_process_id);
                }
            }
        }
    }
    reap_ended_children(ended_process_ids);
    Ok((pty_owner, pty_size_by_pane_id, HashMap::new()))
}

/// The index of every pane the resume header records in conflict with another.
///
/// A pane id named more than once, a process id other than `0` carried by more
/// than one pane, and a descriptor carried by more than one pane each put every
/// pane sharing it in the set. A process id of `0` names no child and may
/// repeat.
///
/// Before → after: a header naming `A(pid 4821)`, `B(pid 4821)`, `C(pid 5000)`
/// → `{0, 1}`. A header naming `A`, `A` → `{0, 1}`. A header naming `A(fd 7)`,
/// `B(fd 9)` → `{}`.
fn find_conflicting_carried_pane_indexes(resume_header: &ResumeHeader) -> HashSet<usize> {
    let mut pane_indexes_by_pane_id: HashMap<PaneId, Vec<usize>> = HashMap::new();
    let mut pane_indexes_by_process_id: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut pane_indexes_by_terminal_file_descriptor: HashMap<i32, Vec<usize>> = HashMap::new();
    for (pane_index, carried_pane) in resume_header.carried_panes.iter().enumerate() {
        pane_indexes_by_pane_id
            .entry(carried_pane.pane_id)
            .or_default()
            .push(pane_index);
        if carried_pane.process_id != 0 {
            pane_indexes_by_process_id
                .entry(carried_pane.process_id)
                .or_default()
                .push(pane_index);
        }
        if let Some(terminal_file_descriptor) = carried_pane.terminal_fd {
            pane_indexes_by_terminal_file_descriptor
                .entry(terminal_file_descriptor)
                .or_default()
                .push(pane_index);
        }
    }
    pane_indexes_by_pane_id
        .into_values()
        .chain(pane_indexes_by_process_id.into_values())
        .chain(pane_indexes_by_terminal_file_descriptor.into_values())
        .filter(|pane_indexes| pane_indexes.len() > 1)
        .flatten()
        .collect()
}

/// Take one pane back from the terminal descriptor and process id the header
/// carried, onto `pty_backend`.
///
/// What the number names is checked before this process owns it.
///
/// 1. A number that names no pseudoterminal master is refused: an ordinary
///    file, a pipe, this process's own standard error, or nothing at all never
///    becomes a pane's terminal.
/// 2. A master becomes an owned descriptor. A recorded terminal name that
///    differs from its current name refuses the pane and closes that master.
///    A header that recorded no name leaves step 1 to decide.
///
/// Close-on-exec goes back on the descriptor once both steps pass. The exit
/// status the header carried goes to the pane as well: a child an earlier
/// image reaped is reported with the code it ended with.
///
/// Before → after: the header carries `terminal_fd = 7` and
/// `terminal_name = "/dev/ttys009"` for pane 3, and descriptor 7 is now the
/// master of `/dev/ttys011` → the sentence naming both terminals comes back and
/// descriptor 7 is closed.
///
/// # Errors
/// Returns the sentence naming a pane the header carried no descriptor for, the
/// sentence naming a descriptor that is no pseudoterminal master, the sentence
/// naming a descriptor whose terminal is not the one the header recorded, the OS
/// error of a descriptor whose flags cannot be set, and the failure of a pane
/// the backend could not take back.
#[cfg(unix)]
fn take_one_pane_back(
    pty_backend: &Arc<PortablePtyBackend>,
    carried_pane: &resume::CarriedPane,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let terminal_file_descriptor = carried_pane.terminal_fd.ok_or_else(|| {
        format!(
            "pane {} carried no terminal descriptor, so it cannot be taken back",
            carried_pane.pane_id
        )
    })?;
    let Some(current_terminal_name) = find_terminal_master_name(terminal_file_descriptor) else {
        return Err(format!(
            "pane {} carried descriptor {terminal_file_descriptor}, which names no pseudoterminal master, \
             so it cannot be taken back",
            carried_pane.pane_id
        )
        .into());
    };
    // SAFETY: `find_terminal_master_name` proved the descriptor open. Nothing
    // else in this process owns it: it came across the exec, and
    // `find_conflicting_carried_pane_indexes` keeps a descriptor that two panes
    // carry away from this function.
    let terminal_file = unsafe { OwnedFd::from_raw_fd(terminal_file_descriptor) };
    if let Some(carried_terminal_name) = &carried_pane.terminal_name {
        if *carried_terminal_name != current_terminal_name {
            return Err(format!(
                "pane {} carried descriptor {terminal_file_descriptor} as the master of {carried_terminal_name}, which is now \
                 the master of {current_terminal_name}, so it cannot be taken back",
                carried_pane.pane_id
            )
            .into());
        }
    }
    set_descriptor_close_on_exec(terminal_file.as_raw_fd(), true)?;
    pty_backend.adopt(
        carried_pane.pane_id,
        terminal_file,
        carried_pane.process_id,
        carried_pane.get_pty_size(),
        carried_pane.exit_status,
    )?;
    Ok(())
}

/// Close one carried pane's terminal descriptor.
///
/// What the number names is read first: only a pseudoterminal master is closed.
/// A number that names an ordinary file, a pipe, a socket or this process's own
/// standard error is left open and logged.
///
/// Before → after: the header carries `terminal_fd = 2` and descriptor 2 is
/// this process's own standard error → descriptor 2 stays open.
#[cfg(unix)]
fn close_carried_terminal(carried_pane: &resume::CarriedPane) {
    use std::os::fd::{FromRawFd, OwnedFd};

    let Some(terminal_file_descriptor) = carried_pane.terminal_fd else {
        return;
    };
    if find_terminal_master_name(terminal_file_descriptor).is_none() {
        tracing::warn!(
            pane_id = %carried_pane.pane_id,
            terminal_fd = terminal_file_descriptor,
            "the carried state named a descriptor that is no pseudoterminal master; it stays open"
        );
        return;
    }
    // SAFETY: `find_terminal_master_name` proved the descriptor open. No pane
    // owns it, and the caller closes each conflicting descriptor once.
    drop(unsafe { OwnedFd::from_raw_fd(terminal_file_descriptor) });
}

/// Take every pane the header names back by linking to the helper process
/// holding them, and hand back the backend driving them with the size each
/// one's terminal holds.
///
/// The panes never moved: the helper process opened every pseudoconsole and
/// still owns it. Linking names which panes this session claims: the helper
/// ends any it holds that this session does not, and reports any claimed pane
/// it does not hold as ended. The returned sizes name only panes the helper
/// reported as live. The panes
/// [`find_conflicting_carried_pane_indexes`] names are not claimed.
///
/// A link that cannot be made ends the panes over a link of its own. A helper
/// process that answers neither keeps its panes until its own idle window ends
/// it; a link secret or process id that was not passed on leaves no way to
/// reach it at all.
///
/// # Errors
/// Returns the sentence naming the missing link secret or process id, and the
/// failure of a helper process that could not be reached.
#[cfg(windows)]
fn take_panes_back(
    resume_header: &ResumeHeader,
    pty_sink: Arc<dyn PtySink>,
    session_start: &SessionStart,
) -> Result<TakenBackPtyState, Box<dyn std::error::Error>> {
    let supervisor_token = session_start.supervisor_token.as_ref().ok_or(
        "the secret of the link to the process holding the panes was not passed on, \
         so those panes cannot be reached",
    )?;
    let supervisor_process_id = session_start.supervisor_process_id.ok_or(
        "the process id of the process holding the panes was not passed on, \
         so those panes cannot be reached",
    )?;
    let conflicting_pane_indexes = find_conflicting_carried_pane_indexes(resume_header);
    let mut claimed_pane_ids = Vec::new();
    for (pane_index, carried_pane) in resume_header.carried_panes.iter().enumerate() {
        if conflicting_pane_indexes.contains(&pane_index) {
            tracing::warn!(
                pane_id = %carried_pane.pane_id,
                "the carried state names this pane in conflict with another; it is not claimed"
            );
            continue;
        }
        claimed_pane_ids.push(carried_pane.pane_id);
    }
    let pty_owner = match link_to_supervisor(
        session_start.session_id,
        supervisor_process_id,
        &session_start.runtime_directory,
        supervisor_token,
        Arc::clone(&pty_sink),
        &claimed_pane_ids,
    ) {
        Ok(pty_owner) => pty_owner,
        Err(link_error) => {
            // Ending the panes is tried once more over a link of its own.
            release_panes_without_header(
                &session_start.runtime_directory,
                session_start.session_id,
                Some(supervisor_token),
                Some(supervisor_process_id),
                pty_sink,
            );
            return Err(link_error.into());
        }
    };
    let live_pty_size_by_pane_id = pty_owner
        .list_carried_panes()
        .into_iter()
        .map(|carried_pty_pane| (carried_pty_pane.pane_id, carried_pty_pane.pty_size))
        .collect();
    let exit_status_by_pane_id = pty_owner.take_pane_exit_statuses_at_connect();
    Ok((pty_owner, live_pty_size_by_pane_id, exit_status_by_pane_id))
}

/// Release every terminal and every child process this process inherited across
/// the swap, when the resume header does not read or the program path cannot be
/// resolved. The arguments are read on Windows only.
///
/// 1. Every open descriptor above standard error that names a pseudoterminal
///    master is closed, which hangs up the program running in that terminal.
/// 2. Every child [`list_child_process_ids`] names is ended by
///    [`end_carried_child`]. A listing that fails is logged, and no child is
///    ended.
/// 3. Every child ended there is reaped once it has exited, by
///    [`reap_ended_children`].
///
/// The caller holds no pane and no child of its own: every pseudoterminal
/// master this process holds is closed, and every child it has is ended.
///
/// Before → after: a pane child that ignores the hangup, such as
/// `nohup sleep 30` → its process group is ended, and it is reaped.
#[cfg(unix)]
fn release_panes_without_header(
    _runtime_directory: &Path,
    _session_id: SessionId,
    _supervisor_token: Option<&ConnectionToken>,
    _supervisor_process_id: Option<u32>,
    _pty_sink: Arc<dyn PtySink>,
) {
    use std::os::fd::{FromRawFd, OwnedFd};

    for open_file_descriptor in list_open_file_descriptors() {
        if open_file_descriptor <= libc::STDERR_FILENO
            || find_terminal_master_name(open_file_descriptor).is_none()
        {
            continue;
        }
        tracing::warn!(
            terminal_fd = open_file_descriptor,
            "a terminal the previous image carried is closed"
        );
        // SAFETY: the descriptor is open, and this image has opened no terminal
        // yet, so nothing in this process owns it.
        drop(unsafe { OwnedFd::from_raw_fd(open_file_descriptor) });
    }
    let ended_process_ids: Vec<libc::pid_t> = match list_child_process_ids() {
        Ok(child_process_ids) => child_process_ids
            .into_iter()
            .filter_map(end_carried_child)
            .collect(),
        Err(child_process_list_error) => {
            tracing::warn!(
                %child_process_list_error,
                "child processes from the previous image could not be listed"
            );
            Vec::new()
        }
    };
    reap_ended_children(ended_process_ids);
}

/// Every descriptor number this process holds open, read from
/// [`OPEN_FILE_DESCRIPTOR_DIRECTORY`]. The list includes the descriptor the
/// read itself held open, which is closed by the time the list comes back. A
/// directory that cannot be read gives an empty list.
#[cfg(unix)]
fn list_open_file_descriptors() -> Vec<i32> {
    let Ok(descriptor_entries) = std::fs::read_dir(OPEN_FILE_DESCRIPTOR_DIRECTORY) else {
        tracing::warn!(
            directory = OPEN_FILE_DESCRIPTOR_DIRECTORY,
            "the open descriptors could not be listed; no carried terminal is closed"
        );
        return Vec::new();
    };
    descriptor_entries
        .filter_map(Result::ok)
        .filter_map(|descriptor_entry| descriptor_entry.file_name().to_str()?.parse().ok())
        .collect()
}

/// Reap every child `ended_process_ids` names once it has exited, one after
/// another, on a thread of its own. An empty list starts no thread.
///
/// Each `waitpid` names one child and blocks until that child has exited,
/// however long that takes. A child this process starts for a pane of its own
/// is never waited for here. An id that names no child of this process returns
/// at once.
///
/// Before → after: `ended_process_ids = [4821]`, a child killed by `SIGKILL` →
/// its exit status is collected and it is no longer a zombie.
#[cfg(unix)]
fn reap_ended_children(ended_process_ids: Vec<libc::pid_t>) {
    if ended_process_ids.is_empty() {
        return;
    }
    let reaper_spawn_result = std::thread::Builder::new()
        .name("koshi-inherited-child-reaper".to_string())
        .spawn(move || {
            for ended_process_id in ended_process_ids {
                wait_for_child_exit(ended_process_id);
            }
        });
    if let Err(thread_spawn_error) = reaper_spawn_result {
        tracing::warn!(
            %thread_spawn_error,
            "the ended children could not be reaped; each stays a zombie until this process exits"
        );
    }
}

/// End the process group of one pane child the previous image left, and hand
/// back its process id for [`reap_ended_children`].
///
/// The process group is ended by `killpg` with `SIGKILL`. `process_id` is read
/// first, with a `waitpid` that does not wait:
///
/// 1. `0`, and an id that does not fit a positive `i32`, are refused.
/// 2. An id that names no child of this process is refused.
/// 3. A child that has already exited is reaped by that `waitpid`.
/// 4. A running child has its process group ended, and its id comes back.
///
/// `None` comes back in cases 1 to 3, with nothing signalled.
///
/// Before → after: `process_id = 4821`, a running child of this process →
/// `Some(4821)`, and its group is ended. `process_id = 4821`, a process this
/// one did not start → `None`, and nothing is signalled.
#[cfg(unix)]
fn end_carried_child(process_id: u32) -> Option<libc::pid_t> {
    let child_process_id = match libc::pid_t::try_from(process_id) {
        Ok(child_process_id) if child_process_id > 0 => child_process_id,
        _ => {
            tracing::warn!(process_id, "the carried state named no pane child to end");
            return None;
        }
    };
    let mut wait_status: libc::c_int = 0;
    // SAFETY: `waitpid` writes only to `wait_status`, which lives for the
    // call.
    let waited_process_id =
        unsafe { libc::waitpid(child_process_id, &mut wait_status, libc::WNOHANG) };
    if waited_process_id < 0 {
        tracing::warn!(
            process_id,
            "the carried state named a process that is no child of this one; it is left alone"
        );
        return None;
    }
    if waited_process_id > 0 {
        return None;
    }
    let _ = PtyChildKillControl::from_process_id(process_id).force_kill_process_tree();
    Some(child_process_id)
}

/// End every pane the helper process holds, and tell the helper to end itself.
/// A fresh session that follows starts a helper process of its own.
///
/// Linking while claiming no pane is what ends them: the helper process ends
/// every pane the session server does not claim.
///
/// This path and [`take_panes_back`] both build the helper's address from
/// `runtime_directory`, `session_id` and `supervisor_process_id`. The link
/// presents `supervisor_token`. When either of those two is `None`, no link is
/// made and nothing is released. Nothing here reads the resume header.
#[cfg(windows)]
fn release_panes_without_header(
    runtime_directory: &Path,
    session_id: SessionId,
    supervisor_token: Option<&ConnectionToken>,
    supervisor_process_id: Option<u32>,
    pty_sink: Arc<dyn PtySink>,
) {
    let Some(supervisor_token) = supervisor_token else {
        return;
    };
    let Some(supervisor_process_id) = supervisor_process_id else {
        return;
    };
    let Ok(pty_owner) = link_to_supervisor(
        session_id,
        supervisor_process_id,
        runtime_directory,
        supervisor_token,
        pty_sink,
        &[],
    ) else {
        return;
    };
    end_every_pane(&pty_owner);
}

/// Open the link to the helper process holding `session_id`'s panes, claiming
/// `claimed_pane_ids` and no other pane.
///
/// `supervisor_process_id` is that helper's process id, which its address is derived
/// from. The link speaks the protocol version the helper answers in, as
/// [`SupervisorPtyBackend::connect`] states.
///
/// A link that cannot be opened is tried again every
/// [`SUPERVISOR_LINK_POLL_INTERVAL_DURATION`] until
/// [`SUPERVISOR_LINK_WAIT_DURATION`] runs out. That window bounds when the
/// last attempt starts, not how long one attempt lasts. An attempt that
/// reaches the helper waits its own bounded time for each answer, so the call
/// can return up to one answer wait past the window.
///
/// # Errors
/// Returns the last failure of a helper process that never answered.
#[cfg(windows)]
fn link_to_supervisor(
    session_id: SessionId,
    supervisor_process_id: u32,
    runtime_directory: &Path,
    supervisor_token: &ConnectionToken,
    pty_sink: Arc<dyn PtySink>,
    claimed_pane_ids: &[PaneId],
) -> Result<Arc<PtyOwner>, koshi_pty::error::PtyError> {
    let supervisor_socket_address =
        compute_supervisor_socket_address(runtime_directory, session_id, supervisor_process_id);
    let supervisor_link_deadline = Instant::now() + SUPERVISOR_LINK_WAIT_DURATION;
    loop {
        let linked_pty_owner = SupervisorPtyBackend::connect(
            &supervisor_socket_address,
            supervisor_token.clone(),
            Arc::clone(&pty_sink),
            claimed_pane_ids,
        );
        match linked_pty_owner {
            Ok(connected_pty_backend) => return Ok(Arc::new(connected_pty_backend)),
            Err(link_error) if Instant::now() >= supervisor_link_deadline => {
                return Err(link_error)
            }
            Err(_) => std::thread::sleep(SUPERVISOR_LINK_POLL_INTERVAL_DURATION),
        }
    }
}

/// The size each pane the header names holds, keyed by pane.
fn build_carried_pty_sizes(resume_header: &ResumeHeader) -> HashMap<PaneId, PtySize> {
    resume_header
        .carried_panes
        .iter()
        .map(|carried_pane| (carried_pane.pane_id, carried_pane.get_pty_size()))
        .collect()
}

/// Bind this session's control socket and write the endpoint file advertising
/// it, under the reach `--allow-other-users` and the `koshi.kdl` layer
/// `app_config_layer` give it on Linux and macOS. On Windows both have no
/// effect: only this user reaches the socket.
///
/// Every bind of this session's socket goes through here: the first one, and
/// the one a rebuilt session takes. The token a client waits for changes once
/// per bind.
///
/// The socket checks the program file on each connection it takes, through
/// `session_start.executable_watch`. When that file holds another koshi
/// version, the session restarts into it. It answers `koshi debug events` from
/// `recent_event_ring`, the ring the session's server records into.
///
/// # Errors
/// Returns the failure of an address that could not be bound or an endpoint
/// file that could not be written.
fn bind_session_socket(
    session_start: &SessionStart,
    #[cfg_attr(not(unix), allow(unused_variables))] app_config_layer: Option<&PartialKoshiConfig>,
    pty_owner: &Arc<PtyOwner>,
    runtime_event_sender: &Sender<RuntimeEvent>,
    recent_event_ring: &Arc<RecentEventRing>,
) -> Result<IpcServer, IpcError> {
    #[cfg(unix)]
    let other_users_policy = koshi_link::config::resolve_other_users_policy(
        app_config_layer,
        session_start.is_other_user_access_allowed,
        session_start.config_directory.as_deref(),
    );
    #[cfg(windows)]
    let other_users_policy = None;
    IpcServer::start(
        &session_start.runtime_directory,
        session_start.session_id,
        runtime_event_sender.clone(),
        Arc::clone(recent_event_ring),
        other_users_policy,
        Some(ImageReplacement {
            executable_watch: Arc::clone(&session_start.executable_watch),
            restart_check: build_restart_check(
                pty_owner,
                session_start.executable_watch.get_executable_path(),
            ),
        }),
        koshi_paths::resolve_uploads_directory(),
    )
}

/// Bind the session's control socket under the `koshi.kdl` layer
/// `app_config_layer`, and print the ready line to `ready_output`, on the terms
/// [`report_ready`] states for `is_resumed`.
///
/// # Errors
/// Returns the failure of a control socket that could not be bound, or of a
/// ready line that could not be written on a first run. Before either failure
/// is returned, [`end_every_pane`] ends every pane `pty_owner` holds.
fn start_serving_session(
    pty_owner: &Arc<PtyOwner>,
    session_start: &SessionStart,
    app_config_layer: Option<&PartialKoshiConfig>,
    is_resumed: bool,
    runtime_event_sender: &Sender<RuntimeEvent>,
    recent_event_ring: &Arc<RecentEventRing>,
    ready_output: &mut dyn Write,
) -> Result<IpcServer, Box<dyn std::error::Error>> {
    let ipc_server = match bind_session_socket(
        session_start,
        app_config_layer,
        pty_owner,
        runtime_event_sender,
        recent_event_ring,
    ) {
        Ok(ipc_server) => ipc_server,
        Err(bind_error) => {
            end_every_pane(pty_owner);
            return Err(bind_error.into());
        }
    };
    if let Err(ready_line_error) = report_ready(&ipc_server, is_resumed, ready_output) {
        end_every_pane(pty_owner);
        return Err(ready_line_error);
    }
    Ok(ipc_server)
}

/// Print the one JSON line saying where this session's control socket is, to
/// `ready_output`. A running session server prints it to standard output.
///
/// `is_resumed` marks a run that came up from carried state. On a resume run a
/// failed write is logged at debug level and passed over: the router read this
/// line when it first started the session and has closed its end of the pipe.
/// On a first run a failed write is a failed start.
///
/// # Errors
/// Returns the failure of a first run whose ready line could not be written.
fn report_ready(
    ipc_server: &IpcServer,
    is_resumed: bool,
    ready_output: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let ready_message = SessionServerReady {
        protocol_version: ROUTER_PROTOCOL_VERSION,
        socket_address: ipc_server.get_socket_address().to_string(),
    };
    let ready_line = serde_json::to_string(&ready_message)?;
    match writeln!(ready_output, "{ready_line}").and_then(|()| ready_output.flush()) {
        Ok(()) => Ok(()),
        Err(ready_line_write_error) if is_resumed => {
            tracing::debug!(%ready_line_write_error, "nothing was reading the ready line after the swap");
            Ok(())
        }
        Err(ready_line_write_error) => Err(ready_line_write_error.into()),
    }
}

/// What a restart request must promise before this session accepts it: the
/// binary at `executable_path` can be run, that binary reads the resume file
/// this build writes, every pane `pty_owner` holds can cross the swap, and no
/// pane is still being written to.
fn build_restart_check(pty_owner: &Arc<PtyOwner>, executable_path: &Path) -> RestartCheck {
    let executable_path = executable_path.to_path_buf();
    let pty_owner = Arc::clone(pty_owner);
    // The three checks this process makes on its own run first; the new binary
    // is run only once all three pass. A file that is not runnable, or that
    // does not read this build's resume file, is an unfit program file; a pane
    // without a terminal descriptor or with a writer that does not settle is a
    // pane not ready.
    Arc::new(move || {
        is_binary_runnable(&executable_path)
            .map_err(|refusal_reason| RestartRefusal::UnfitProgramFile { refusal_reason })?;
        can_carry_panes(&pty_owner.list_carried_panes())
            .map_err(|refusal_reason| RestartRefusal::PaneNotReady { refusal_reason })?;
        pty_owner
            .flush_writers()
            .map_err(|flush_writers_error| RestartRefusal::PaneNotReady {
                refusal_reason: flush_writers_error.to_string(),
            })?;
        read_resume_support(&executable_path)
            .and_then(|resume_support| {
                reads_the_format_this_build_writes(resume_support, &executable_path)
            })
            .map_err(|refusal_reason| RestartRefusal::UnfitProgramFile { refusal_reason })
    })
}

/// Which resume-file formats the binary at `executable_path` takes back, as
/// `<executable_path> resume-support` prints them.
///
/// A binary that cannot run on this machine, such as a broken download or one
/// built for another architecture, fails here, before the swap.
///
/// The first line of the binary's standard output is read through
/// [`read_first_output_line`]: a stream that ends before a newline gives
/// whatever it held. The wait lasts at most [`RESUME_SUPPORT_WAIT_DURATION`],
/// and the binary is ended either way. This runs on the thread that asks for
/// the restart.
///
/// # Errors
/// Returns the sentence naming the binary and what is wrong with it.
fn read_resume_support(executable_path: &Path) -> Result<ResumeSupport, String> {
    match read_first_output_line(
        executable_path,
        RESUME_SUPPORT_SUBCOMMAND,
        RESUME_SUPPORT_WAIT_DURATION,
    ) {
        Ok(resume_support_line) => {
            parse_resume_support(resume_support_line.trim()).map_err(|resume_support_parse_error| {
                format!(
                    "the binary at {} {resume_support_parse_error}",
                    executable_path.display()
                )
            })
        }
        Err(OutputLineError::NotStarted(process_spawn_error)) => Err(format!(
            "the binary at {} could not be run: {process_spawn_error}",
            executable_path.display()
        )),
        Err(OutputLineError::NoLineInTime) => Err(format!(
            "the binary at {} did not say which resume formats it reads within {} seconds",
            executable_path.display(),
            RESUME_SUPPORT_WAIT_DURATION.as_secs()
        )),
    }
}

/// The resume-file formats one line of `koshi resume-support` names.
///
/// # Errors
/// Returns the sentence naming what the line held instead.
fn parse_resume_support(resume_support_line: &str) -> Result<ResumeSupport, String> {
    serde_json::from_str(resume_support_line).map_err(|resume_support_parse_error| {
        format!("does not say which resume formats it reads: {resume_support_parse_error}")
    })
}

/// Whether a build reading the formats `resume_support` names can read the resume file
/// this build writes.
///
/// # Errors
/// Returns the sentence naming both ranges.
fn reads_the_format_this_build_writes(
    resume_support: ResumeSupport,
    executable_path: &Path,
) -> Result<(), String> {
    if (resume_support.minimum_resume_format..=resume_support.maximum_resume_format)
        .contains(&RESUME_FORMAT)
    {
        return Ok(());
    }
    Err(format!(
        "the binary at {} reads resume formats {} to {}, and this one reads {RESUME_FORMAT_MIN} \
         to {RESUME_FORMAT} and writes {RESUME_FORMAT}",
        executable_path.display(),
        resume_support.minimum_resume_format,
        resume_support.maximum_resume_format
    ))
}

/// Start the one-shot timer that closes the wait for the clients whose records
/// came across an image swap.
///
/// The timer thread first waits while `koshi update` or `koshi restart-servers`
/// holds the update lock in `runtime_directory`
/// ([`wait_for_update_lock_release`]). Then it sleeps `grace_window_duration`
/// and sends [`RuntimeEvent::DropUnclaimedClients`] with the
/// [`Server::get_grace_window_id`] that `session_server` has when this is
/// called. A server with another id drops that event. A lock file that cannot
/// be opened, or a shared lock that cannot be taken, logs one warning, and the
/// sleep starts at once. A timer thread that cannot start logs one warning, and
/// the event is sent at once.
///
/// Each of those clients that attaches again before the timer fires keeps its
/// focus, zoom, scroll offset and selection. Whoever is left when the timer
/// fires is detached. Example: an update that restarts this session and then
/// holds its lock for 40 more seconds, with a `grace_window_duration` of 60
/// seconds, detaches a client that has not come back 100 seconds after the
/// restart.
fn start_reconnect_deadline(
    runtime_directory: &Path,
    session_server: &Server,
    grace_window_duration: Duration,
    runtime_event_sender: &Sender<RuntimeEvent>,
) {
    let runtime_directory = runtime_directory.to_path_buf();
    let grace_window_id = session_server.get_grace_window_id();
    let timer_event_sender = runtime_event_sender.clone();
    let timer_spawn_result = std::thread::Builder::new()
        .name("koshi-session-reconnect".to_string())
        .spawn(move || {
            if let Err(lock_error) = wait_for_update_lock_release(&runtime_directory) {
                tracing::warn!(
                    %lock_error,
                    "could not wait for the update lock; the grace window of the clients that have not come back starts now"
                );
            }
            std::thread::sleep(grace_window_duration);
            send_drop_unclaimed_clients(&timer_event_sender, grace_window_id);
        });
    if let Err(thread_spawn_error) = timer_spawn_result {
        tracing::warn!(
            %thread_spawn_error,
            "the grace window timer could not start; the clients that have not come back are detached now"
        );
        send_drop_unclaimed_clients(runtime_event_sender, grace_window_id);
    }
}

/// Send [`RuntimeEvent::DropUnclaimedClients`] for the grace window
/// `grace_window_id`, closed now.
fn send_drop_unclaimed_clients(runtime_event_sender: &Sender<RuntimeEvent>, grace_window_id: u64) {
    let _ = runtime_event_sender.send(RuntimeEvent::DropUnclaimedClients {
        grace_window_id,
        unclaimed_client_deadline: SystemTime::now(),
    });
}

/// Put the session back to serving in this process after the swap was
/// abandoned: every pane's reader goes back to its terminal, and the accepted
/// restart is taken back. The serve loop the caller returns to no longer asks
/// for the swap.
///
/// Called only from the abandon paths that run before any client was told and
/// before any state moved.
fn restore_session_serving(mut session_server: Server, pty_owner: &Arc<PtyOwner>) -> Server {
    pty_owner.resume_readers();
    session_server.cancel_restart();
    session_server
}

/// Replace this process's image with the binary it was started from, carrying
/// the whole session and every pane across.
///
/// The swap runs in this order:
///
/// 1. Apply the inbox, hold every pane's reader still and apply what the
///    readers handed over ([`hold_pane_readers`]), then wait for every pane's
///    writer to finish. Once the readers are parked, no byte has been read
///    from a terminal without reaching an engine. Each pass hands every client
///    what it produced: the escape a copy queued for a client's own terminal
///    goes out here. Every pass detaches a client that hung up.
/// 2. Tell every attached client, and wait until each one holds that frame,
///    for 1 second at most. From here every path ends with a socket carrying
///    a fresh token, or ends every pane and returns the failure.
/// 3. Wait for every told client to leave, applying the inbox on each pass. A
///    client that read the frame step 2 wrote sends `Leaving` and writes
///    nothing after it: its connection ends once the session has read every
///    key, paste, mouse round and command it sent. All of them are applied
///    here. The wait ends after [`CLIENTS_LEFT_WAIT_DURATION`] even when a
///    client that stopped reading its socket has not left. The intake then
///    refuses every request with `Restarting`, and a last pass applies what was
///    handed over before. Nothing arrives after that pass. The serving threads
///    get [`UNANSWERED_REQUESTS_WAIT_DURATION`] to write the answers that pass
///    gave and the refusals. Then wait for the kills of panes that left the
///    session ([`Server::wait_for_pane_kills`]): every way out of the swap
///    after this point holds no kill.
/// 4. Carry the state out, which first writes a release for every mouse
///    button a client still holds ([`Server::carry_out`]), and wait for every
///    pane's writer again: no byte the session took for a child — a typed key,
///    a paste, a reply to a device query, a mouse release — is still queued in
///    a writer thread. Then write the carried state, withdraw the control
///    socket, and replace the image. The new image binds the socket again.
///
/// A session that keeps serving on either check in step 4 — a pane's writer
/// that will not settle, or carried state that cannot be written — keeps the
/// control socket it is already serving on and rotates its connection token.
/// The address is bound again only after the socket has been withdrawn for a
/// new image that then failed to start.
///
/// A quit requested by an inbox pass before step 2 abandons the swap and
/// ends the session in this process, on the terms [`run_session_serve_loop`] states.
///
/// `Ok(None)` means the session now runs in another process and this one ends
/// without touching a single pane. `Ok(Some(..))` hands back the server and the
/// control socket the session keeps serving on, which is what a swap that could
/// not start leaves behind; a swap abandoned on a quit comes back the same way,
/// with the quit standing on the server for the serve loop to end on.
///
/// # Errors
/// Returns the failure of a session that can neither swap nor be put back,
/// after [`end_every_pane`] has ended every pane.
fn swap_session_image(
    mut session_server: Server,
    ipc_server: IpcServer,
    pty_owner: &Arc<PtyOwner>,
    session_start: &SessionStart,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<Option<(Server, IpcServer)>, Box<dyn std::error::Error>> {
    apply_queued_runtime_events(&mut session_server, DetachPolicy::Apply);

    // Nothing has been told and nothing has moved. A pane whose reader cannot
    // be held still leaves the session as it was, with every client still
    // streaming. So do the two checks below.
    if let Err(pause_readers_error) = hold_pane_readers(&mut session_server, pty_owner) {
        tracing::warn!(
            %pause_readers_error,
            "the panes could not be held still; the session keeps serving"
        );
        return Ok(Some((
            restore_session_serving(session_server, pty_owner),
            ipc_server,
        )));
    }

    // A quit requested by either pass above ends the session in this
    // process: the serve loop the caller returns to reads the quit and ends on
    // the terms that loop states.
    if session_server.is_quit_requested() {
        tracing::info!("a quit arrived while the swap was starting; the session is ending");
        return Ok(Some((
            restore_session_serving(session_server, pty_owner),
            ipc_server,
        )));
    }

    // The pass above queues the replies to the device queries carried in the
    // chunks the parked readers delivered. The writers are waited on after it.
    if let Err(flush_writers_error) = pty_owner.flush_writers() {
        tracing::warn!(
            %flush_writers_error,
            "a pane is still being written to; the session keeps serving"
        );
        return Ok(Some((
            restore_session_serving(session_server, pty_owner),
            ipc_server,
        )));
    }

    session_server.announce_restarting();

    // Every told client sends `Leaving` and writes nothing after it: its
    // connection ends once the session has read every key, paste, mouse round
    // and command it sent while the frame above was on its way. Each pass
    // applies what those connections handed over, then sleeps until the inbox
    // holds the next event: a client's input, its detach, which arrives after
    // its connection left the attached count, or a pane's output. The wait ends
    // after CLIENTS_LEFT_WAIT_DURATION.
    let client_leave_deadline = Instant::now() + CLIENTS_LEFT_WAIT_DURATION;
    loop {
        drain_held_runtime_events(&mut session_server, DetachPolicy::Skip);
        let attached_client_count = ipc_server.count_attached_connections();
        if attached_client_count == 0 {
            break;
        }
        let remaining_duration = client_leave_deadline.saturating_duration_since(Instant::now());
        if remaining_duration.is_zero() {
            tracing::warn!(
                clients = attached_client_count,
                "a client did not leave within the wait; what it sends now is not read"
            );
            break;
        }
        match session_server
            .get_inbox_receiver()
            .recv_timeout(remaining_duration)
        {
            Ok(runtime_event) => {
                handle_held_runtime_event(&mut session_server, runtime_event, DetachPolicy::Skip);
            }
            Err(RecvTimeoutError::Timeout) => {}
            // No sender is left: no client can hand over anything more.
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Nothing a client sends reaches the session from here: each request that
    // needs the session is refused with `Restarting`, and did not run. The
    // pass below is the last one, and it applies what was handed over before.
    // Each client action request, each forward start, and each viewer open or
    // clipboard request whose client sent no answer is then answered by the
    // session. The wait after it lets each
    // serving thread write the answer that pass gave, and the refusal of each
    // `Commit` a `Prepared` request waits for.
    ipc_server.start_refusing_requests();
    apply_held_runtime_events(&mut session_server, DetachPolicy::Skip);
    session_server.answer_client_actions_at_session_ending(SessionEnding::Restarting);
    session_server.answer_forward_starts_at_session_ending(SessionEnding::Restarting);
    session_server.answer_viewer_requests_at_session_ending();
    let unanswered_request_count =
        ipc_server.wait_until_requests_answered(Instant::now() + UNANSWERED_REQUESTS_WAIT_DURATION);
    if unanswered_request_count > 0 {
        tracing::warn!(
            unanswered_request_count,
            "a request still waits for its answer to be written; its connection ends with the swap"
        );
    }

    // Every kill of a pane that left the session ends here. No command is
    // applied after the pass above: no kill starts after this wait, and no
    // killed pane is among the carried panes listed below.
    session_server.wait_for_pane_kills();

    // A quit requested by the pass above rides the swap out in the carried
    // state, with its kind; the session does not end here. The next image
    // serves until each carried client has attached again or its window has
    // closed, and ends then. A `core:quit` only detaches its client and
    // carries nothing.
    if session_server.is_quit_requested() {
        tracing::info!("a quit arrived while the swap was starting; the next image carries it out");
    }

    let carried_pty_panes = pty_owner.list_carried_panes();
    let Some((resume_header, resume_body)) = session_server.carry_out(&carried_pty_panes) else {
        tracing::error!("this process holds no session to carry; the session keeps serving");
        let restored_session_server = restore_session_serving(session_server, pty_owner);
        if let Err(token_rotation_error) = ipc_server.rotate_token() {
            end_every_pane(pty_owner);
            return Err(token_rotation_error.into());
        }
        return Ok(Some((restored_session_server, ipc_server)));
    };

    #[cfg(unix)]
    let resume_body = {
        let mut resume_body = resume_body;
        resume_body.left_running_child_process_ids =
            pty_owner.list_left_running_child_process_ids();
        resume_body
    };

    let resume_file_path =
        resolve_resume_file_path(&session_start.runtime_directory, session_start.session_id);

    // The pass above handed the panes' writers whatever it applied. The
    // writers are waited on again. A pane that cannot settle puts the session
    // back on a socket carrying a fresh token.
    if let Err(flush_writers_error) = pty_owner.flush_writers() {
        tracing::warn!(
            %flush_writers_error,
            "a pane is still being written to; the session keeps serving"
        );
        // The session keeps the socket it is serving on, and no resume file is
        // written: nothing binds this address again and no sweep finds it
        // withdrawn.
        return resume_readers_and_keep_socket(
            session_server,
            ipc_server,
            pty_owner,
            &resume_header,
            resume_body,
            session_start,
            runtime_event_sender,
        )
        .map(Some);
    }

    // Written before the socket is released. A session that cannot write it
    // keeps the socket it is serving on.
    if let Err(write_resume_file_error) =
        resume::write_resume_file(&resume_file_path, &resume_header, &resume_body)
    {
        tracing::error!(
            %write_resume_file_error,
            "the carried state could not be written; the session keeps serving"
        );
        return resume_readers_and_keep_socket(
            session_server,
            ipc_server,
            pty_owner,
            &resume_header,
            resume_body,
            session_start,
            runtime_event_sender,
        )
        .map(Some);
    }

    // The socket name, viewer socket paths and the endpoint file are released
    // before the new image binds them, and before the rebuild below binds them
    // again.
    session_server.remove_viewer_socket_paths();
    ipc_server.shutdown();

    if start_replacement_image(session_start, &resume_header, &resume_file_path) {
        return Ok(None);
    }

    resume_readers_and_rebuild(
        session_server,
        pty_owner,
        &resume_header,
        resume_body,
        session_start,
        runtime_event_sender,
    )
    .map(Some)
}

/// Start the image replacing this one, from the state written at `resume_file_path`.
///
/// `true` means the session runs in another process from here and this one
/// ends. On Unix that answer never comes back: `execvp` replaces this process
/// in place. A return means the swap did not start, and every pane's terminal
/// has its close-on-exec flag back. `false` is that failure, logged with its
/// cause.
#[cfg(unix)]
fn start_replacement_image(
    session_start: &SessionStart,
    resume_header: &ResumeHeader,
    resume_file_path: &Path,
) -> bool {
    match keep_terminals_across_exec(resume_header) {
        Err(terminal_carry_error) => {
            tracing::error!(%terminal_carry_error, "a pane's terminal could not be carried; the session keeps serving");
        }
        // The call returns only when the exec failed, having put the SIGPIPE
        // ignore back.
        Ok(()) => {
            let restart_error = restart_session_by_exec(session_start, resume_file_path);
            tracing::error!(
                %restart_error,
                "the new image could not be started; the session keeps serving"
            );
        }
    }
    // No image was replaced: every terminal takes back the close-on-exec flag
    // it was carried without.
    put_close_on_exec_back(resume_header);
    false
}

/// Start the image replacing this one, from the state written at `resume_file_path`.
///
/// `true` means the new image was started and the session runs in it from here.
/// `false` is a start that failed, logged with its cause. The panes stay in the
/// helper process either way.
#[cfg(windows)]
fn start_replacement_image(
    session_start: &SessionStart,
    _resume_header: &ResumeHeader,
    resume_file_path: &Path,
) -> bool {
    match hand_over_session_to_new_image(session_start, resume_file_path) {
        Ok(()) => true,
        Err(image_start_error) => {
            tracing::error!(%image_start_error, "the new image could not be started; the session keeps serving");
            false
        }
    }
}

/// Hold every pane's reader still, and apply everything it handed over, in
/// this order:
///
/// 1. Tell every reader to park (`pause_readers`).
/// 2. Apply the inbox and every pane's queued output
///    ([`apply_held_runtime_events`]). On Unix, each reader queues at most one
///    more chunk before it parks, and a reader waiting for room in a full
///    queue finishes its push during this pass. On Windows, `pause_readers`
///    returns once every frame the supervisor wrote is queued, and nothing is
///    queued after it.
/// 3. On Unix, wait until every reader has parked.
/// 4. Apply the inbox and every pane's queued output again.
///
/// Afterwards no byte has been read from a terminal without reaching an
/// engine. Both passes detach a client that hung up.
///
/// # Errors
/// Returns the error of `pause_readers`. Nothing is applied then.
fn hold_pane_readers(
    session_server: &mut Server,
    pty_owner: &PtyOwner,
) -> Result<(), koshi_pty::error::PtyError> {
    pty_owner.pause_readers()?;
    apply_held_runtime_events(session_server, DetachPolicy::Apply);
    #[cfg(unix)]
    pty_owner.wait_until_readers_parked();
    apply_held_runtime_events(session_server, DetachPolicy::Apply);
    Ok(())
}

/// What a pass over the runtime inbox does with a `ClientDetached` it takes.
///
/// Every pass before the restart is announced takes [`DetachPolicy::Apply`]:
/// the session keeps serving without that client whether the swap starts or
/// is abandoned. The passes after the announce take [`DetachPolicy::Skip`]:
/// the swap carries each told client's record across, and the client attaches
/// again onto it. The grace window after the swap drops a record nobody
/// claims.
#[derive(Clone, Copy)]
enum DetachPolicy {
    /// Apply it: a client that hung up leaves the session's records.
    Apply,
    /// Pass it over: the client keeps its record.
    Skip,
}

/// Apply everything already waiting in the runtime inbox
/// ([`handle_inbox_events`]), then hand every client whose frame is due what
/// applying it produced ([`Server::push_due_frames`]). A wake for a pane's
/// output queue is taken in, and the output it names waits for that pane's
/// turn in the serve loop.
fn apply_queued_runtime_events(session_server: &mut Server, detach_policy: DetachPolicy) {
    handle_inbox_events(session_server, detach_policy);
    session_server.push_due_frames(Instant::now());
}

/// Apply everything already waiting in the runtime inbox and in every pane's
/// output queue ([`drain_held_runtime_events`]), then hand every client whose
/// frame is due what applying it produced ([`Server::push_due_frames`]).
fn apply_held_runtime_events(session_server: &mut Server, detach_policy: DetachPolicy) {
    drain_held_runtime_events(session_server, detach_policy);
    session_server.push_due_frames(Instant::now());
}

/// Apply every event the runtime inbox holds and every chunk and exit the
/// output queues hold, inbox first, until the inbox and every queue are empty.
/// Pushes no frames. Called only after the readers were told to park
/// (`pause_readers`): each reader then queues at most one more chunk, and the
/// loop ends.
fn drain_held_runtime_events(session_server: &mut Server, detach_policy: DetachPolicy) {
    loop {
        handle_inbox_events(session_server, detach_policy);
        if !session_server.has_queued_pane_output() {
            return;
        }
        session_server.drain_pane_output_queues();
    }
}

/// Apply every event the runtime inbox holds, each through
/// [`handle_held_runtime_event`], and push no frames.
fn handle_inbox_events(session_server: &mut Server, detach_policy: DetachPolicy) {
    while let Ok(runtime_event) = session_server.get_inbox_receiver().try_recv() {
        handle_held_runtime_event(session_server, runtime_event, detach_policy);
    }
}

/// Apply `runtime_event`, unless it is a [`RuntimeEvent::ClientDetached`] and
/// `detach_policy` is [`DetachPolicy::Skip`].
fn handle_held_runtime_event(
    session_server: &mut Server,
    runtime_event: RuntimeEvent,
    detach_policy: DetachPolicy,
) {
    if matches!(
        (detach_policy, &runtime_event),
        (DetachPolicy::Skip, RuntimeEvent::ClientDetached { .. })
    ) {
        return;
    }
    let _ = session_server.handle_runtime_event(runtime_event);
}

/// Put the session back on its feet in this process after a swap that did not
/// start, from the state it had already carried out.
///
/// The panes were never released: the backend still holds every one and every
/// watcher is still on its child. The readers pick up where they stopped, and
/// the rebuilt server drives every pane the header names through that same
/// backend.
///
/// The `koshi.kdl` now on disk is read once here. The rebuilt session runs on
/// it, and the control socket is bound again under it, with a fresh token.
/// Each warning the read produced posts a `Warning` to the session's
/// notification queue ([`post_config_warnings`]). The caller has already
/// withdrawn the socket the session was serving on.
///
/// The resume file is deleted on every way out of this call.
///
/// # Errors
/// Returns the failure of a control socket that could not be bound, after
/// [`end_every_pane`] has ended every pane.
fn resume_readers_and_rebuild(
    session_server: Server,
    pty_owner: &Arc<PtyOwner>,
    resume_header: &ResumeHeader,
    resume_body: ResumeBody,
    session_start: &SessionStart,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, IpcServer), Box<dyn std::error::Error>> {
    let (app_config_layer, config_warnings) =
        load_app_config_file(session_start.config_directory.as_deref())
            .into_app_config_layer_and_warnings();
    let mut rebuilt_session = resume_session_readers(
        session_server,
        pty_owner,
        resume_header,
        resume_body,
        app_config_layer.clone(),
    );

    let bound_session_socket = bind_session_socket(
        session_start,
        app_config_layer.as_ref(),
        pty_owner,
        runtime_event_sender,
        rebuilt_session.get_recent_event_ring(),
    );
    let _ = std::fs::remove_file(resolve_resume_file_path(
        &session_start.runtime_directory,
        session_start.session_id,
    ));
    let session_socket = match bound_session_socket {
        Ok(session_socket) => session_socket,
        Err(bind_error) => {
            end_every_pane(pty_owner);
            return Err(bind_error.into());
        }
    };
    rebuilt_session.start_viewer_socket_listeners(
        &session_start.runtime_directory,
        session_start.session_id,
        runtime_event_sender.clone(),
    );
    finish_session_resume(
        &mut rebuilt_session,
        &session_start.runtime_directory,
        runtime_event_sender,
    );
    post_config_warnings(
        &mut rebuilt_session,
        session_start.session_id,
        &config_warnings,
    );
    Ok((rebuilt_session, session_socket))
}

/// Put the session back on its feet in this process, on `session_socket`, from the
/// state it had already carried out, on the `koshi.kdl` now on disk.
///
/// `session_socket` keeps its address and rotates its connection token. The panes were
/// never released, and the resume file is deleted. Each warning the read of
/// `koshi.kdl` produced posts a `Warning` to the session's notification queue
/// ([`post_config_warnings`]).
///
/// # Errors
/// Returns the failure of advertising the fresh token, after
/// [`end_every_pane`] has ended every pane. The resume file is deleted
/// either way.
fn resume_readers_and_keep_socket(
    session_server: Server,
    session_socket: IpcServer,
    pty_owner: &Arc<PtyOwner>,
    resume_header: &ResumeHeader,
    resume_body: ResumeBody,
    session_start: &SessionStart,
    runtime_event_sender: &Sender<RuntimeEvent>,
) -> Result<(Server, IpcServer), Box<dyn std::error::Error>> {
    let (app_config_layer, config_warnings) =
        load_app_config_file(session_start.config_directory.as_deref())
            .into_app_config_layer_and_warnings();
    let mut rebuilt_session = resume_session_readers(
        session_server,
        pty_owner,
        resume_header,
        resume_body,
        app_config_layer,
    );

    let token_rotation_result = session_socket.rotate_token();
    let _ = std::fs::remove_file(resolve_resume_file_path(
        &session_start.runtime_directory,
        session_start.session_id,
    ));
    if let Err(token_rotation_error) = token_rotation_result {
        end_every_pane(pty_owner);
        return Err(token_rotation_error.into());
    }
    rebuilt_session.start_viewer_socket_listeners(
        &session_start.runtime_directory,
        session_start.session_id,
        runtime_event_sender.clone(),
    );
    finish_session_resume(
        &mut rebuilt_session,
        &session_start.runtime_directory,
        runtime_event_sender,
    );
    post_config_warnings(
        &mut rebuilt_session,
        session_start.session_id,
        &config_warnings,
    );
    Ok((rebuilt_session, session_socket))
}

/// Post each of `config_warnings` as a `Warning` with its own text to session
/// `session_id`'s notification queue, in order
/// ([`Server::post_session_notification`]).
fn post_config_warnings(
    session_server: &mut Server,
    session_id: SessionId,
    config_warnings: &[String],
) {
    for config_warning in config_warnings {
        session_server.post_session_notification(
            session_id,
            NotificationSeverity::Warning,
            config_warning,
            None,
            None,
        );
    }
}

/// The line of [`SessionServerStartDetails`] the router wrote to this process's
/// standard input.
///
/// # Errors
/// The failure to read the line, and a line that is not the details.
pub fn read_start_details() -> std::io::Result<SessionServerStartDetails> {
    let mut details_line = String::new();
    std::io::stdin().lock().read_line(&mut details_line)?;
    serde_json::from_str(&details_line).map_err(std::io::Error::from)
}

/// Record on the session what `start_details` says about its start. For a
/// login shell that gave no environment, post a warning that the session runs
/// on the router's environment.
fn apply_start_details(
    session_server: &mut Server,
    session_id: SessionId,
    start_details: SessionServerStartDetails,
) {
    if let Some(session_start) = start_details.session_start {
        session_server.set_session_start(session_id, session_start);
    }
    if let Some(login_shell) = start_details.unread_login_shell {
        session_server.post_session_notification(
            session_id,
            NotificationSeverity::Warning,
            &format!(
                "the login shell {login_shell} gave no environment within {} seconds, so this \
                 session has the environment of the router",
                LOGIN_ENVIRONMENT_TIME_LIMIT_DURATION.as_secs()
            ),
            None,
            None,
        );
    }
}

/// End every pane `pty_owner` holds with [`KillPolicy::Tree`]. Each pane leaves
/// `pty_owner`. On Windows it then sends `Shutdown` to the process holding the
/// panes, and that process ends. A kill or a send that fails is passed over.
fn end_every_pane(pty_owner: &PtyOwner) {
    for carried_pty_pane in pty_owner.list_carried_panes() {
        let _ = pty_owner.kill_pane(carried_pty_pane.pane_id, KillPolicy::Tree);
    }
    #[cfg(windows)]
    let _ = pty_owner.shutdown_supervisor();
}

/// Resume every pane's reader and build the session back from `resume_body`, on the
/// `koshi.kdl` layer `app_config_layer`. Touches no control socket.
fn resume_session_readers(
    mut session_server: Server,
    pty_owner: &Arc<PtyOwner>,
    resume_header: &ResumeHeader,
    resume_body: ResumeBody,
    app_config_layer: Option<PartialKoshiConfig>,
) -> Server {
    session_server.stop_viewer_socket_listeners();
    pty_owner.resume_readers();

    let pty_backend: Arc<dyn PtyBackend> = pty_owner.clone();
    let recent_event_ring = Arc::clone(session_server.get_recent_event_ring());
    Server::resume(
        pty_backend,
        session_server.into_inbox_receiver(),
        recent_event_ring,
        app_config_layer,
        resume_body,
        resume_header.resume_format,
        build_carried_pty_sizes(resume_header),
        HashMap::new(),
    )
}

/// Apply what the inbox holds, taking detaches, and arm the grace window a
/// carried client has to attach again in ([`start_reconnect_deadline`] with
/// [`UNCLAIMED_CLIENT_GRACE_WINDOW_DURATION`], against the update lock in
/// `runtime_directory`).
///
/// A detach for a client still awaiting its re-attach is dropped by the
/// runtime; a client that attached again and then hung up is detached here.
fn finish_session_resume(
    rebuilt_session: &mut Server,
    runtime_directory: &Path,
    runtime_event_sender: &Sender<RuntimeEvent>,
) {
    apply_queued_runtime_events(rebuilt_session, DetachPolicy::Apply);
    start_reconnect_deadline(
        runtime_directory,
        rebuilt_session,
        UNCLAIMED_CLIENT_GRACE_WINDOW_DURATION,
        runtime_event_sender,
    );
}

/// The command that starts the image replacing this one: the same session, in
/// the same directory, under the same `--allow-other-users` flag, coming up
/// from the carried state at `resume_file_path`.
fn build_resume_command(
    session_start: &SessionStart,
    resume_file_path: &Path,
) -> std::process::Command {
    let mut process_command =
        std::process::Command::new(session_start.executable_watch.get_executable_path());
    process_command
        .arg(SESSION_SERVER_SUBCOMMAND)
        .arg(session_start.session_id.to_string())
        .arg(&session_start.session_name)
        .arg(RUNTIME_DIRECTORY_FLAG)
        .arg(&session_start.runtime_directory)
        .arg(RESUME_FLAG)
        .arg(resume_file_path);
    if session_start.is_other_user_access_allowed {
        process_command.arg(ALLOW_OTHER_USERS_FLAG);
    }
    if let Some(supervisor_token) = &session_start.supervisor_token {
        process_command
            .arg(SUPERVISOR_TOKEN_FLAG)
            .arg(supervisor_token.expose_secret());
    }
    if let Some(supervisor_process_id) = session_start.supervisor_process_id {
        process_command
            .arg(SUPERVISOR_PID_FLAG)
            .arg(supervisor_process_id.to_string());
    }
    process_command
}

/// Let every terminal the header names cross the image swap, by clearing the
/// close-on-exec flag the descriptor carries.
///
/// The new image sets the flag again the moment it takes the pane back.
///
/// # Errors
/// Returns the OS error of a descriptor whose flags could not be read or
/// written.
#[cfg(unix)]
fn keep_terminals_across_exec(resume_header: &ResumeHeader) -> std::io::Result<()> {
    for carried_pane in &resume_header.carried_panes {
        if let Some(terminal_file_descriptor) = carried_pane.terminal_fd {
            set_descriptor_close_on_exec(terminal_file_descriptor, false)?;
        }
    }
    Ok(())
}

/// Put the close-on-exec flag back on every terminal the header names, after a
/// swap that did not happen. A descriptor without the flag is inherited by the
/// next pane's child.
#[cfg(unix)]
fn put_close_on_exec_back(resume_header: &ResumeHeader) {
    for carried_pane in &resume_header.carried_panes {
        if let Some(terminal_file_descriptor) = carried_pane.terminal_fd {
            let _ = set_descriptor_close_on_exec(terminal_file_descriptor, true);
        }
    }
}

/// Replace this process's running image with the binary the session was started
/// from. The call returns only when the exec failed, and hands back that error,
/// on the terms
/// [`exec_and_keep_ignoring_sigpipe`](koshi_link::process::exec_and_keep_ignoring_sigpipe)
/// states.
///
/// A successful exec keeps every pane's terminal, whose close-on-exec flag was
/// cleared just before. The process id does not change: each pane's child
/// keeps its parent and can still be waited on.
#[cfg(unix)]
fn restart_session_by_exec(
    session_start: &SessionStart,
    resume_file_path: &Path,
) -> std::io::Error {
    koshi_link::process::exec_and_keep_ignoring_sigpipe(&mut build_resume_command(
        session_start,
        resume_file_path,
    ))
}

/// Start the binary the session was started from as the image replacing this
/// one, and leave it to bind the socket this process has already withdrawn.
///
/// The new image is detached with a process group of its own and no console,
/// and its input and output go nowhere. An error means nothing was started.
#[cfg(windows)]
fn hand_over_session_to_new_image(
    session_start: &SessionStart,
    resume_file_path: &Path,
) -> std::io::Result<()> {
    koshi_host::detached_process::configure_detached_process(&mut build_resume_command(
        session_start,
        resume_file_path,
    ))
    .spawn()
    .map(|_| ())
}

/// Serve the runtime inbox until the session ends, one
/// [`Server::run_dispatch_pass`] at a time: apply the events the inbox holds,
/// give one pane with queued output its turn, hand a fresh snapshot to any
/// subscriber that lost a critical event, push each attached client whose view
/// changed its frame once its frame pace lets it go, and stop once the inbox
/// loses its last sender, a [`RuntimeEvent::Quit`] arrives, a quit is
/// requested — in this loop or before it was entered, the swap included — no pane is left running, or a restart is due.
///
/// A quit waits while any client is still expected back from an image swap,
/// at most until that client's reconnect window closes. A session with no pane
/// left running ends either way.
///
/// A command forwarded over the control socket and a discovery query asking
/// what this session holds both arrive here as events.
///
/// This process paints nothing itself; the frames it builds go out over the
/// socket to the clients attached to it.
fn run_session_serve_loop(session_server: &mut Server) -> ServeOutcome {
    loop {
        // A quit requested outside this loop ends the session before the
        // wait below: the image swap applies whatever the inbox holds, and the
        // rebuild after a swap that did not start applies it again.
        //
        // A session still expecting a client back from an image swap keeps
        // serving until that client attaches or its window closes.
        if session_server.is_quit_requested() && !session_server.is_awaiting_client() {
            return ServeOutcome::Ended;
        }
        let should_quit = match session_server.run_dispatch_pass() {
            DispatchPassOutcome::InboxClosed => return ServeOutcome::Ended,
            DispatchPassOutcome::QuitEventHandled => true,
            DispatchPassOutcome::Served => false,
        };
        if (should_quit || session_server.is_quit_requested())
            && !session_server.is_awaiting_client()
        {
            return ServeOutcome::Ended;
        }
        if !session_server.has_active_panes() {
            return ServeOutcome::Ended;
        }
        if session_server.is_restart_requested() {
            return ServeOutcome::Restart;
        }
    }
}
