//! `koshi doctor`: check this machine's koshi installation and print one row
//! per check.
//!
//! Every fact the checks read is gathered once into a
//! [`crate::doctor::DoctorContext`] — the platform directories, `koshi.kdl`, the
//! environment variables a pane inherits, the remote access grant file, and
//! the running router. The checks themselves read only that context and touch
//! the filesystem only where a check names a file operation of its own.
//!
//! The checks run in print order, each one a name and a function. A check
//! answers [`crate::doctor::Verdict::Ok`], [`crate::doctor::Verdict::Warn`] or
//! [`crate::doctor::Verdict::Fail`] with the fact behind it and what to do
//! about it. The whole table reaches stdout before [`crate::doctor::run_doctor_checks`]
//! returns, and a run with any [`crate::doctor::Verdict::Fail`] row ends in
//! [`koshi_link::error::CliError::Runtime`].

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::byte_count::format_byte_count;
use koshi_core::client::{compute_client_number, TerminalFocus};
use koshi_core::discovery::ClientDiscovery;
use koshi_core::process::SpawnSpec;
use koshi_core::text::{format_counted_noun, sanitize_reported_text};
use koshi_ipc::remote_state::is_remote_access_enabled;
use koshi_ipc::remote_tokens::TokenStore;
use koshi_ipc::session_folder::has_saved_server_stored_edits;
use koshi_ipc::tls::format_certificate_fingerprint;

use crate::autostart;
use crate::cli::OutputFormat;
use crate::output::{self, ConfigMismatch};
use crate::remote_access::is_router_on_named_address;
use koshi_ipc::router::{RemoteAccessStatus, RemoteListenSetting, RemotePortClosedReason};
use koshi_link::config::{load_remote_listen_setting, AppConfigOutcome, LoadedAppConfig};
use koshi_link::discovery;
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client::SERVER_ANSWER_TIMEOUT_DURATION;
use koshi_link::progress_line::ProgressLine;
use koshi_link::router_client::{
    format_router_end_step, query_running_router_remote_status, RunningRouterRemoteStatus,
};
use koshi_observability::logging::{resolve_log_file_path, LogFileOwner};
use koshi_paths::RuntimeDirectoryRule;
use koshi_runtime::upload_receiver::{
    parse_upload_folder_name, UploadFolderName, STAGING_FOLDER_LIFETIME_DURATION,
};

/// What one check concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The check found what it looks for.
    Ok,
    /// The check found something that still works and is worth reading.
    Warn,
    /// The check found something koshi cannot work through.
    Fail,
}

/// One check's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorOutcome {
    /// What the check concluded.
    pub verdict: Verdict,
    /// The fact behind the verdict, on one line and holding no newline.
    pub reason: String,
    /// What to do about it, or `None` when there is nothing to do.
    pub help: Option<String>,
    /// The full text behind a shortened `reason`, or `None` when `reason`
    /// already says the whole thing. `--format json` prints it and the table
    /// leaves it out.
    pub detail: Option<String>,
}

impl DoctorOutcome {
    /// A [`Verdict::Ok`] answer carrying `reason`, no help and no detail.
    fn build_success_outcome(reason: String) -> DoctorOutcome {
        DoctorOutcome {
            verdict: Verdict::Ok,
            reason: format_single_line(reason),
            help: None,
            detail: None,
        }
    }

    /// A [`Verdict::Warn`] answer carrying `reason` and `help`, and no detail.
    fn build_warning_outcome(reason: String, help: &str) -> DoctorOutcome {
        DoctorOutcome {
            verdict: Verdict::Warn,
            reason: format_single_line(reason),
            help: Some(help.to_string()),
            detail: None,
        }
    }

    /// A [`Verdict::Fail`] answer carrying `reason` and `help`, and no detail.
    fn build_failure_outcome(reason: String, help: &str) -> DoctorOutcome {
        DoctorOutcome {
            verdict: Verdict::Fail,
            reason: format_single_line(reason),
            help: Some(help.to_string()),
            detail: None,
        }
    }

    /// The same answer carrying `detail` as the full text behind its `reason`.
    fn with_detail(mut self, detail: String) -> DoctorOutcome {
        self.detail = Some(detail);
        self
    }
}

/// One check: what it is called, and the function that runs it.
struct DoctorCheck {
    /// The name printed in the `check` column, e.g. `"runtime directory"`.
    check_name: &'static str,
    /// Runs the check against the gathered context.
    run_check: DoctorCheckRun,
}

/// How one [`DoctorCheck`] answers.
enum DoctorCheckRun {
    /// One row for the check.
    One(fn(&DoctorContext) -> DoctorOutcome),
    /// One row for each item the check reports, all named after the check.
    OnePerItem(fn(&DoctorContext) -> Vec<DoctorOutcome>),
}

/// Every check `koshi doctor` runs, in print order.
const DOCTOR_CHECKS: &[DoctorCheck] = &[
    DoctorCheck {
        check_name: "config",
        run_check: DoctorCheckRun::One(check_config),
    },
    DoctorCheck {
        check_name: "shell",
        run_check: DoctorCheckRun::One(check_shell),
    },
    DoctorCheck {
        check_name: "terminal",
        run_check: DoctorCheckRun::One(check_terminal),
    },
    DoctorCheck {
        check_name: "runtime directory",
        run_check: DoctorCheckRun::One(check_runtime_directory),
    },
    DoctorCheck {
        check_name: "log directory",
        run_check: DoctorCheckRun::One(check_log_directory),
    },
    DoctorCheck {
        check_name: "session log file",
        run_check: DoctorCheckRun::One(check_session_log_file),
    },
    DoctorCheck {
        check_name: "router log file",
        run_check: DoctorCheckRun::One(check_router_log_file),
    },
    DoctorCheck {
        check_name: "router",
        run_check: DoctorCheckRun::One(check_router),
    },
    DoctorCheck {
        check_name: "session directory",
        run_check: DoctorCheckRun::One(check_session_directory),
    },
    DoctorCheck {
        check_name: "remote access",
        run_check: DoctorCheckRun::One(check_remote_access),
    },
    DoctorCheck {
        check_name: "remote listener",
        run_check: DoctorCheckRun::One(check_remote_listener),
    },
    DoctorCheck {
        check_name: "remote connections",
        run_check: DoctorCheckRun::One(check_remote_connections),
    },
    DoctorCheck {
        check_name: "autostart",
        run_check: DoctorCheckRun::One(check_autostart),
    },
    DoctorCheck {
        check_name: "uploads",
        run_check: DoctorCheckRun::One(check_uploads),
    },
    #[cfg(target_os = "linux")]
    DoctorCheck {
        check_name: "session folder",
        run_check: DoctorCheckRun::One(check_session_folder),
    },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    DoctorCheck {
        check_name: "session folder edits",
        run_check: DoctorCheckRun::OnePerItem(check_session_folder_edits),
    },
    DoctorCheck {
        check_name: "terminal focus",
        run_check: DoctorCheckRun::OnePerItem(check_terminal_focus),
    },
    DoctorCheck {
        check_name: "viewer socket path",
        run_check: DoctorCheckRun::OnePerItem(check_viewer_socket_paths),
    },
];

/// The environment variable naming the program a new pane runs: `"SHELL"` on
/// Unix, `"COMSPEC"` on Windows.
#[cfg(not(windows))]
const SHELL_ENVIRONMENT_VARIABLE: &str = "SHELL";
#[cfg(windows)]
const SHELL_ENVIRONMENT_VARIABLE: &str = "COMSPEC";

/// Where the program a new pane runs was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellSource {
    /// `koshi.kdl`'s `terminal.default-shell`.
    Config,
    /// `SHELL` (Unix) or `COMSPEC` (Windows), set and not empty.
    Environment,
    /// The built-in default, `/bin/sh` on Unix and `cmd.exe` on Windows.
    Fallback,
}

/// Everything the checks read, gathered once.
pub struct DoctorContext {
    /// The directory `koshi.kdl` lives in, or `None` when this machine
    /// reports no home directory.
    pub config_directory: Option<PathBuf>,
    /// What the one read of `koshi.kdl` at start found. The config check
    /// validates `koshi.kdl` from it and parses no text again.
    pub app_config_outcome: AppConfigOutcome,
    /// The private runtime directory holding the endpoint files, or `None`
    /// when this machine reports no home directory.
    /// [`DoctorContext::runtime_directory_rule`] names the rule that produced it.
    pub runtime_directory: Option<PathBuf>,
    /// The rule that produced [`DoctorContext::runtime_directory`], or `None` when this
    /// machine reports no home directory.
    pub runtime_directory_rule: Option<RuntimeDirectoryRule>,
    /// The runtime directory's permission bits, `None` on Windows, when this
    /// machine reports no home directory, and when the directory could not be
    /// read.
    pub runtime_directory_mode: Option<u32>,
    /// The directory koshi writes its log files in, or `None` when this
    /// machine reports no home directory.
    pub log_directory: Option<PathBuf>,
    /// The log file of the session this command runs inside, read from
    /// `KOSHI_SESSION_ID`; `Ok(None)` when the command runs outside a pane;
    /// the message naming what is wrong when `KOSHI` is set and the rest of
    /// the in-session identity is missing or malformed.
    pub session_log_file: Result<Option<PathBuf>, String>,
    /// The log file the router writes: `koshi-log-router.log` in
    /// [`DoctorContext::log_directory`]. When this machine reports no home
    /// directory, the bare file name, which names a file in the directory the
    /// router runs in.
    pub router_log_file: PathBuf,
    /// The machine-wide directory your sessions are also advertised in while
    /// `koshi.kdl`'s `allow-other-users` is on, as
    /// [`compute_shared_sessions_base_directory`](koshi_link::config::compute_shared_sessions_base_directory)
    /// gives it. `None` while it is off, and always `None` on Windows.
    pub shared_sessions_directory: Option<PathBuf>,
    /// The program a new pane runs.
    pub shell: PathBuf,
    /// Where [`DoctorContext::shell`] was read from.
    pub shell_source: ShellSource,
    /// `PATH`, used to find a shell named without a directory.
    pub path_entries: Option<OsString>,
    /// `TERM`, or `None` when it is unset or empty.
    pub term: Option<String>,
    /// `COLORTERM`, or `None` when it is unset or empty.
    pub colorterm: Option<String>,
    /// `koshi.kdl`'s `remote-listen` address, or `None` when it names none.
    pub remote_listen_address: Option<SocketAddr>,
    /// Whether remote access is switched on for this user, as
    /// [`is_remote_access_enabled`] reads it.
    pub is_remote_access_enabled: bool,
    /// `koshi.kdl`'s `logging.enabled`.
    pub is_logging_enabled: bool,
    /// How many remote access grants still stand, or the message naming why
    /// they could not be read.
    pub standing_grant_count: Result<usize, String>,
    /// What asking the running router for its remote access status produced.
    pub router_remote_status: RunningRouterRemoteStatus,
    /// While no router runs, the names of the saved servers whose session
    /// folder state holds an edit that the server does not have, in store
    /// order, or the message naming why the saved servers could not be read.
    /// Empty while a router runs or answers nothing, and when this machine
    /// reports no home directory.
    pub stored_edit_server_names: Result<Vec<String>, String>,
    /// Why the listen address of the running router is not the one its
    /// `koshi.kdl` names, or the `koshi.kdl` read at start when the router names
    /// none. `None` when they agree, and when no router answered.
    pub remote_config_mismatch: Option<ConfigMismatch>,
    /// The sentence that names the `koshi.kdl` the running router reads and the
    /// one read at start. `None` when both are one file, and when no router
    /// answered or it names no file.
    pub other_router_file_fact: Option<String>,
    /// The finished and unfinished upload folders in the uploads folder of
    /// this machine and the bytes of every file inside them, or the message
    /// naming why a folder or a file could not be read. `None` when this
    /// machine reports no home directory.
    pub upload_folders: Option<Result<UploadFolderUse, String>>,
    /// `koshi.kdl`'s `file-transfer.upload-cleanup-days` as the router's
    /// cleaner reads it ([`koshi_link::config::resolve_upload_cleanup_days`]):
    /// `None` keeps every upload.
    pub upload_cleanup_days: Option<u32>,
    /// The clients attached to the sessions of this machine, with their
    /// terminal focus, as one discovery request read them. `None` when this
    /// machine reports no home directory.
    pub attached_clients: Option<AttachedClientCensus>,
    /// Variable names every session gives a fixed viewer socket path.
    pub viewer_socket_variables: Vec<String>,
    /// The program path that the autostart registration names, `None` when
    /// nothing is registered, or the reason why the system cannot say.
    pub autostart_program: Option<Result<PathBuf, String>>,
    /// The program this koshi runs, or `None` when it cannot be read.
    pub program_path: Option<PathBuf>,
}

/// The clients one discovery request found attached to the sessions of this
/// machine.
#[derive(Debug, Clone)]
pub struct AttachedClientCensus {
    /// How many sessions of this user answered.
    pub running_session_count: usize,
    /// Each attached client, beside the name of the session it is attached
    /// to.
    pub session_clients: Vec<(String, ClientDiscovery)>,
    /// How many running sessions did not answer, as
    /// [`Discovered::unasked_session_count`](discovery::Discovered::unasked_session_count)
    /// counts them.
    pub unasked_session_count: usize,
    /// How many paths the listings of sessions could not read, as
    /// [`Discovered::unread_path_count`](discovery::Discovered::unread_path_count)
    /// counts them.
    pub unread_path_count: usize,
}

/// How many finished and unfinished uploads the uploads folder holds, and
/// their sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadFolderUse {
    /// The finished upload folders.
    pub finished_folder_count: usize,
    /// The bytes of every file inside the finished folders.
    pub finished_byte_count: u64,
    /// The staging folders of uploads whose bytes still arrive.
    pub unfinished_folder_count: usize,
    /// The bytes of every file inside the staging folders.
    pub unfinished_byte_count: u64,
}

impl DoctorContext {
    /// Gather every fact the checks need: `koshi.kdl` as `loaded_app_config`
    /// read it at start, and from this machine the platform directories, the
    /// rule that produced the runtime directory, the environment, the grant
    /// file, the running router, and the `koshi.kdl` the running router names
    /// when it is not this one, and the autostart registration the system holds.
    /// Format 1 grants are counted in memory. Creates nothing and starts no
    /// router.
    #[must_use]
    pub fn from_current_machine(loaded_app_config: LoadedAppConfig) -> DoctorContext {
        let config_directory = koshi_paths::resolve_config_directory();
        let (runtime_directory, runtime_directory_rule) =
            koshi_paths::resolve_runtime_directory_with_rule().unzip();
        let runtime_directory_mode = runtime_directory.as_deref().and_then(read_directory_mode);
        let server_config =
            koshi_link::config::resolve_server_config(loaded_app_config.find_app_config_layer());
        let shared_sessions_directory =
            koshi_link::config::compute_shared_sessions_base_directory(&server_config);
        let standing_grant_count = match koshi_paths::resolve_data_directory() {
            Some(data_directory) => load_standing_grant_count(&data_directory, SystemTime::now()),
            None => Err("this machine reports no home directory".to_string()),
        };
        let upload_cleanup_days =
            koshi_link::config::resolve_upload_cleanup_days(&loaded_app_config);
        let router_remote_status = match runtime_directory.as_deref() {
            Some(runtime_directory) => query_running_router_remote_status(
                runtime_directory,
                Instant::now() + SERVER_ANSWER_TIMEOUT_DURATION,
            ),
            None => RunningRouterRemoteStatus::NotRunning,
        };
        let stored_edit_server_names =
            match (&router_remote_status, koshi_paths::resolve_data_directory()) {
                (RunningRouterRemoteStatus::NotRunning, Some(data_directory)) => {
                    list_stored_edit_server_names(&data_directory)
                }
                _ => Ok(Vec::new()),
            };
        let config_file_path = config_directory
            .as_deref()
            .map(|config_directory| config_directory.join("koshi.kdl"));
        let (other_router_file_fact, remote_config_mismatch) = match &router_remote_status {
            RunningRouterRemoteStatus::Answered(remote_access_status) => {
                let router_config_file_path = remote_access_status.config_file_path.as_deref();
                let other_router_file_fact = output::describe_other_router_file(
                    router_config_file_path,
                    config_file_path.as_deref(),
                );
                let remote_listen_setting = match router_config_file_path {
                    Some(router_config_file_path)
                        if config_file_path.is_none() || other_router_file_fact.is_some() =>
                    {
                        load_remote_listen_setting(router_config_file_path)
                    }
                    _ => loaded_app_config.get_remote_listen_setting(),
                };
                let is_mismatch = !is_router_on_named_address(
                    &remote_listen_setting,
                    remote_access_status.remote_listen_address,
                );
                let remote_config_mismatch = is_mismatch.then(|| match router_config_file_path {
                    Some(router_config_file_path) => ConfigMismatch::FileChanged {
                        config_file_path: router_config_file_path.to_path_buf(),
                        remote_listen_setting,
                    },
                    None => ConfigMismatch::UnnamedRouterFile {
                        config_file_path,
                        remote_listen_setting,
                    },
                });
                (other_router_file_fact, remote_config_mismatch)
            }
            RunningRouterRemoteStatus::NotRunning
            | RunningRouterRemoteStatus::PreviousRelease
            | RunningRouterRemoteStatus::NoAnswer { .. } => (None, None),
        };
        let attached_clients = runtime_directory.as_deref().map(|runtime_directory| {
            let discovered_sessions = fetch_session_overviews_with_waiting_line(
                runtime_directory,
                shared_sessions_directory.as_deref(),
            );
            AttachedClientCensus {
                running_session_count: discovered_sessions.count_own_sessions(),
                unasked_session_count: discovered_sessions.unasked_session_count,
                unread_path_count: discovered_sessions.unread_path_count,
                session_clients: discovered_sessions
                    .sessions
                    .into_iter()
                    .flat_map(|session_overview| {
                        let session_name = session_overview.session.session_name;
                        session_overview
                            .clients
                            .into_iter()
                            .map(move |client_discovery| (session_name.clone(), client_discovery))
                    })
                    .collect(),
            }
        });
        DoctorContext {
            config_directory,
            app_config_outcome: loaded_app_config.app_config_outcome,
            runtime_directory,
            runtime_directory_rule,
            runtime_directory_mode,
            log_directory: koshi_observability::logging::resolve_log_directory(),
            session_log_file: InSessionContext::from_env()
                .map(|in_session_context| {
                    in_session_context.map(|in_session_context| {
                        resolve_log_file_path(LogFileOwner::Session {
                            session_id: in_session_context.session_id,
                        })
                    })
                })
                .map_err(|in_session_error| in_session_error.to_string()),
            router_log_file: resolve_log_file_path(LogFileOwner::Router),
            shared_sessions_directory,
            shell: match &server_config.terminal.default_shell {
                Some(program) => PathBuf::from(program),
                None => SpawnSpec::build_default_shell(None, BTreeMap::new()).program,
            },
            shell_source: match &server_config.terminal.default_shell {
                Some(_) => ShellSource::Config,
                None if std::env::var_os(SHELL_ENVIRONMENT_VARIABLE)
                    .is_some_and(|environment_value| !environment_value.is_empty()) =>
                {
                    ShellSource::Environment
                }
                None => ShellSource::Fallback,
            },
            path_entries: std::env::var_os("PATH"),
            term: std::env::var_os("TERM")
                .and_then(|environment_value| environment_value.into_string().ok())
                .filter(|environment_value| !environment_value.is_empty()),
            colorterm: std::env::var_os("COLORTERM")
                .and_then(|environment_value| environment_value.into_string().ok())
                .filter(|environment_value| !environment_value.is_empty()),
            remote_listen_address: server_config.remote_listen_address,
            is_remote_access_enabled: koshi_paths::resolve_data_directory()
                .is_some_and(|data_directory| is_remote_access_enabled(&data_directory)),
            is_logging_enabled: server_config.logging.is_enabled,
            standing_grant_count,
            router_remote_status,
            stored_edit_server_names,
            remote_config_mismatch,
            other_router_file_fact,
            upload_folders: koshi_paths::resolve_uploads_directory().map(|uploads_directory| {
                measure_upload_folders(&uploads_directory)
                    .map_err(|measure_error| measure_error.to_string())
            }),
            upload_cleanup_days,
            attached_clients,
            viewer_socket_variables: server_config.viewer_socket_variables,
            autostart_program: autostart::find_registered_program(),
            program_path: koshi_host::program_path::resolve_program_path().ok(),
        }
    }
}

/// Count the finished upload folders in `uploads_directory`, the names
/// [`parse_upload_folder_name`] reads as finished, and add up the bytes of
/// every file inside them. Count the staging folders, whose uploads still
/// arrive, and add up the bytes inside them. A staging record file counts
/// toward neither. A missing uploads folder holds no upload.
///
/// # Errors
/// The OS error of a folder or a file that cannot be read
/// ([`measure_file_bytes_under`]).
fn measure_upload_folders(uploads_directory: &Path) -> std::io::Result<UploadFolderUse> {
    let mut upload_folder_use = UploadFolderUse {
        finished_folder_count: 0,
        finished_byte_count: 0,
        unfinished_folder_count: 0,
        unfinished_byte_count: 0,
    };
    let directory_entries = match std::fs::read_dir(uploads_directory) {
        Ok(directory_entries) => directory_entries,
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(upload_folder_use);
        }
        Err(read_error) => return Err(read_error),
    };
    for directory_entry in directory_entries {
        let directory_entry = directory_entry?;
        let Some(upload_folder_name) = directory_entry
            .file_name()
            .to_str()
            .and_then(parse_upload_folder_name)
        else {
            continue;
        };
        match upload_folder_name {
            UploadFolderName::Finished { .. } => {
                upload_folder_use.finished_folder_count += 1;
                upload_folder_use.finished_byte_count +=
                    measure_file_bytes_under(directory_entry.path())?;
            }
            UploadFolderName::Staging { .. } => {
                upload_folder_use.unfinished_folder_count += 1;
                upload_folder_use.unfinished_byte_count +=
                    measure_file_bytes_under(directory_entry.path())?;
            }
            UploadFolderName::StagingRecord { .. } => {}
        }
    }
    Ok(upload_folder_use)
}

/// Add up the bytes of every file at or under `top_path`. A symbolic link
/// counts its own size and is not followed. A path that is gone when it is
/// read counts no byte: a staging folder that its upload renamed to the
/// finished name, or a finished folder that the cleaner deleted, during the
/// walk.
///
/// # Errors
/// The OS error of a folder or a file that cannot be read for any other
/// reason.
fn measure_file_bytes_under(top_path: PathBuf) -> std::io::Result<u64> {
    let mut byte_count = 0;
    let mut measured_paths = vec![top_path];
    while let Some(measured_path) = measured_paths.pop() {
        let entry_metadata = match measured_path.symlink_metadata() {
            Ok(entry_metadata) => entry_metadata,
            Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(read_error) => return Err(read_error),
        };
        if !entry_metadata.is_dir() {
            byte_count += entry_metadata.len();
            continue;
        }
        let child_entries = match std::fs::read_dir(&measured_path) {
            Ok(child_entries) => child_entries,
            Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(read_error) => return Err(read_error),
        };
        for child_entry in child_entries {
            measured_paths.push(child_entry?.path());
        }
    }
    Ok(byte_count)
}

fn load_standing_grant_count(
    data_directory: &Path,
    current_time: SystemTime,
) -> Result<usize, String> {
    let token_store = koshi_ipc::remote_migration::load_token_store_for_diagnostics(data_directory)
        .map_err(|store_error| store_error.to_string())?;
    Ok(count_standing_grants(&token_store, current_time))
}

/// How long the census of attached clients runs before `koshi doctor` says
/// that it waits for it: 500 milliseconds.
const WAITING_LINE_DELAY_DURATION: Duration = Duration::from_millis(500);

/// Ask every session this machine advertises to describe itself, as
/// [`discovery::fetch_all_session_overviews`] does.
///
/// When the answers take longer than [`WAITING_LINE_DELAY_DURATION`], a line
/// on stderr reads [`format_waiting_line_text`] for the sessions asked until
/// the last answer arrives or the deadline passes. The line is erased before
/// this returns. A census that asks no session draws no line.
fn fetch_session_overviews_with_waiting_line(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
) -> discovery::Discovered {
    let answer_deadline = Instant::now() + SERVER_ANSWER_TIMEOUT_DURATION;
    let census_plan =
        discovery::plan_session_census(runtime_directory, shared_sessions_base_directory);
    let asked_session_count = census_plan.session_asks.len();
    if asked_session_count == 0 {
        return discovery::fetch_planned_session_overviews(
            runtime_directory,
            census_plan,
            answer_deadline,
        );
    }
    let (census_end_sender, census_end_receiver) = mpsc::channel::<()>();
    thread::scope(|census_scope| {
        census_scope.spawn(move || {
            if census_end_receiver.recv_timeout(WAITING_LINE_DELAY_DURATION)
                != Err(mpsc::RecvTimeoutError::Timeout)
            {
                return;
            }
            let mut waiting_line = ProgressLine::from_stderr();
            waiting_line.show_text(&format_waiting_line_text(asked_session_count));
            let _ = census_end_receiver.recv();
        });
        let discovered_sessions = discovery::fetch_planned_session_overviews(
            runtime_directory,
            census_plan,
            answer_deadline,
        );
        drop(census_end_sender);
        discovered_sessions
    })
}

/// The text of the line `koshi doctor` draws while `asked_session_count`
/// sessions have not all answered: `1` gives
/// `waiting for 1 session to answer…`, and `3` gives
/// `waiting for 3 sessions to answer…`.
fn format_waiting_line_text(asked_session_count: usize) -> String {
    format!(
        "waiting for {} to answer…",
        format_counted_noun(asked_session_count, "session", "sessions")
    )
}

/// One row of the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheckRow {
    /// The check's name.
    pub check_name: &'static str,
    /// What the check concluded.
    pub outcome: DoctorOutcome,
}

/// Run every check against `doctor_context`, in print order.
#[must_use]
pub fn build_doctor_check_rows(doctor_context: &DoctorContext) -> Vec<DoctorCheckRow> {
    DOCTOR_CHECKS
        .iter()
        .flat_map(|doctor_check| {
            let outcomes = match doctor_check.run_check {
                DoctorCheckRun::One(run_check) => vec![run_check(doctor_context)],
                DoctorCheckRun::OnePerItem(run_check) => run_check(doctor_context),
            };
            outcomes.into_iter().map(|outcome| DoctorCheckRow {
                check_name: doctor_check.check_name,
                outcome,
            })
        })
        .collect()
}

/// Check this machine's koshi installation, with `koshi.kdl` as
/// `loaded_app_config` read it at start, and print one row per check.
///
/// # Errors
/// [`CliError::Runtime`] when any row is [`Verdict::Fail`], after the whole
/// answer has been printed. A [`Verdict::Warn`] row never fails the run.
pub fn run_doctor_checks(
    output_format: OutputFormat,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let doctor_context = DoctorContext::from_current_machine(loaded_app_config);
    let check_rows = build_doctor_check_rows(&doctor_context);
    print!("{}", output::render_doctor(&check_rows, output_format));
    build_failure_outcome_from_check_rows(&check_rows).map_or(Ok(()), Err)
}

/// The failure a run ends with when any row failed, naming how many did, or
/// `None` when every row is ok or warn.
fn build_failure_outcome_from_check_rows(check_rows: &[DoctorCheckRow]) -> Option<CliError> {
    let failed_check_count = check_rows
        .iter()
        .filter(|check_row| check_row.outcome.verdict == Verdict::Fail)
        .count();
    if failed_check_count == 0 {
        return None;
    }
    Some(CliError::Runtime {
        detail: format!(
            "{} failed",
            format_counted_noun(failed_check_count, "check", "checks")
        ),
    })
}

fn check_config(doctor_context: &DoctorContext) -> DoctorOutcome {
    let Some(config_directory) = doctor_context.config_directory.as_deref() else {
        return build_no_home_directory_outcome("config");
    };
    let config_report = crate::config_command::validate_config_directory(
        config_directory,
        &doctor_context.app_config_outcome,
    );
    if !config_report.config_file_errors.is_empty() {
        return DoctorOutcome::build_failure_outcome(
            config_report.config_file_errors.join("; "),
            "run `koshi config check` to see each file",
        );
    }
    if config_report.config_report_lines.is_empty() {
        return DoctorOutcome::build_success_outcome(format!(
            "no config file is present in {}",
            config_directory.display()
        ));
    }
    DoctorOutcome::build_success_outcome(format!(
        "{} validated",
        format_counted_noun(
            config_report.config_report_lines.len(),
            "config file",
            "config files"
        )
    ))
}

fn check_shell(doctor_context: &DoctorContext) -> DoctorOutcome {
    let shell_path = doctor_context.shell.display();
    match inspect_program(&doctor_context.shell, doctor_context.path_entries.as_ref()) {
        ProgramAvailability::NotExecutable => DoctorOutcome::build_failure_outcome(
            format!("{shell_path} is on this machine and carries no execute bit"),
            &format!("run `chmod +x {shell_path}`"),
        ),
        ProgramAvailability::Missing => match doctor_context.shell_source {
            ShellSource::Config => DoctorOutcome::build_failure_outcome(
                format!("koshi.kdl names {shell_path}, which is not on this machine"),
                "set terminal.default-shell in koshi.kdl to a shell that exists",
            ),
            ShellSource::Environment | ShellSource::Fallback => {
                DoctorOutcome::build_failure_outcome(
                    format!("a new pane would run {shell_path}, which is not on this machine"),
                    &format!("set {SHELL_ENVIRONMENT_VARIABLE} to a shell that exists"),
                )
            }
        },
        ProgramAvailability::Runnable => match doctor_context.shell_source {
            ShellSource::Config => DoctorOutcome::build_success_outcome(format!(
                "koshi.kdl names {shell_path}, which a new pane runs"
            )),
            ShellSource::Environment => {
                DoctorOutcome::build_success_outcome(format!("a new pane runs {shell_path}"))
            }
            ShellSource::Fallback => DoctorOutcome::build_warning_outcome(
                format!("{SHELL_ENVIRONMENT_VARIABLE} is not set, so a new pane runs {shell_path}"),
                &format!(
                    "set {SHELL_ENVIRONMENT_VARIABLE} to the shell you want a new pane to run"
                ),
            ),
        },
    }
}

fn check_terminal(doctor_context: &DoctorContext) -> DoctorOutcome {
    let help = "set TERM before running koshi, for example TERM=xterm-256color";
    match doctor_context.term.as_deref() {
        None => DoctorOutcome::build_warning_outcome("TERM is not set".to_string(), help),
        Some("dumb") => DoctorOutcome::build_warning_outcome(
            "TERM is dumb, which names a terminal with no cursor control".to_string(),
            help,
        ),
        Some(term) => DoctorOutcome::build_success_outcome(format!(
            "TERM is {term}, COLORTERM is {}",
            doctor_context.colorterm.as_deref().unwrap_or("not set")
        )),
    }
}

/// The runtime directory check: what state the directory is in, and after a
/// `; ` the rule that produced its path.
///
/// `/tmp/koshi-501` ready, named by `KOSHI_RUNTIME_DIR`, gives the reason
/// `"/tmp/koshi-501 is ready; KOSHI_RUNTIME_DIR names it"`.
fn check_runtime_directory(doctor_context: &DoctorContext) -> DoctorOutcome {
    let (Some(runtime_directory), Some(runtime_directory_rule)) = (
        doctor_context.runtime_directory.as_deref(),
        doctor_context.runtime_directory_rule,
    ) else {
        return build_no_home_directory_outcome("runtime");
    };
    let mut check_outcome =
        inspect_runtime_directory(runtime_directory, doctor_context.runtime_directory_mode);
    check_outcome.reason = format_single_line(format!(
        "{}; {}",
        check_outcome.reason,
        format_runtime_directory_rule(runtime_directory_rule)
    ));
    check_outcome
}

fn check_viewer_socket_paths(doctor_context: &DoctorContext) -> Vec<DoctorOutcome> {
    let Some(runtime_directory) = doctor_context.runtime_directory.as_deref() else {
        return vec![build_no_home_directory_outcome("viewer socket")];
    };
    doctor_context
        .viewer_socket_variables
        .iter()
        .map(|variable_name| {
            let socket_address =
                koshi_ipc::endpoint::compute_viewer_socket_address_for_placeholder_session(
                    runtime_directory,
                    variable_name,
                );
            if koshi_ipc::endpoint::is_viewer_socket_path_within_limit(&socket_address) {
                DoctorOutcome::build_success_outcome(format!(
                    "{variable_name} fixed socket path fits: {socket_address}"
                ))
            } else {
                DoctorOutcome::build_warning_outcome(
                    format!(
                        "{variable_name} fixed socket path is too long for this system: {socket_address}"
                    ),
                    "shorten the runtime directory so panes receive the variable",
                )
            }
        })
        .collect()
}

/// The help of a check that fails because no router runs.
const START_ROUTER_STEP: &str = "run `koshi list-sessions`";

/// Why this machine needs a router while none runs: a session of this user
/// runs, or remote access is on and `koshi.kdl` names a remote listen address.
/// `None` when a router was found, and when nothing needs one.
fn find_missing_router_reason(doctor_context: &DoctorContext) -> Option<String> {
    if !matches!(
        doctor_context.router_remote_status,
        RunningRouterRemoteStatus::NotRunning
    ) {
        return None;
    }
    let running_session_count = doctor_context
        .attached_clients
        .as_ref()
        .map_or(0, |attached_client_census| {
            attached_client_census.running_session_count
        });
    if running_session_count > 0 {
        return Some(format!(
            "no router runs beside {}, so no other machine can connect",
            format_counted_noun(running_session_count, "running session", "running sessions")
        ));
    }
    doctor_context
        .remote_listen_address
        .filter(|_| doctor_context.is_remote_access_enabled)
        .map(|remote_listen_address| {
            format!(
                "no router runs, so nothing listens on {remote_listen_address}, the \
                 `remote-listen` address of koshi.kdl"
            )
        })
}

fn check_router(doctor_context: &DoctorContext) -> DoctorOutcome {
    if let Some(missing_router_reason) = find_missing_router_reason(doctor_context) {
        return DoctorOutcome::build_failure_outcome(missing_router_reason, START_ROUTER_STEP);
    }
    match &doctor_context.router_remote_status {
        RunningRouterRemoteStatus::Answered(_) => DoctorOutcome::build_success_outcome(
            "a router answers on its control socket".to_string(),
        ),
        RunningRouterRemoteStatus::NotRunning => {
            DoctorOutcome::build_success_outcome("no koshi is running".to_string())
        }
        RunningRouterRemoteStatus::PreviousRelease => DoctorOutcome::build_failure_outcome(
            "the running router runs koshi 0.4.0 or older, which this koshi cannot talk to"
                .to_string(),
            "run `koshi restart-servers`",
        ),
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: router_error_detail,
            router_process_id,
        } => DoctorOutcome::build_failure_outcome(
            "a router is listening and did not answer".to_string(),
            &format_router_end_step(*router_process_id),
        )
        .with_detail(router_error_detail.clone()),
    }
}

fn check_log_directory(doctor_context: &DoctorContext) -> DoctorOutcome {
    let Some(log_directory) = doctor_context.log_directory.as_deref() else {
        return DoctorOutcome::build_warning_outcome(
            "this machine reports no home directory, so a log file lands in whichever directory koshi is started from"
                .to_string(),
            "give this user a home directory",
        );
    };
    let displayed_path = log_directory.display();
    if !log_directory.exists() {
        return build_absent_directory_outcome(log_directory, "when logging is on");
    }
    match tempfile::NamedTempFile::new_in(log_directory) {
        Ok(writable_file_probe) => {
            drop(writable_file_probe);
            DoctorOutcome::build_success_outcome(format!(
                "{displayed_path} is writable and logging is {}",
                if doctor_context.is_logging_enabled {
                    "on"
                } else {
                    "off"
                }
            ))
        }
        Err(log_directory_error) => DoctorOutcome::build_failure_outcome(
            format!("{displayed_path} cannot be written: {log_directory_error}"),
            &format!("make sure you own {displayed_path}"),
        ),
    }
}

/// Name the log file this session writes. Inside a pane the exact path;
/// outside one the `koshi-log-<session-id>.log` shape; a `Warn` when `KOSHI`
/// is set and the rest of the in-session identity is missing or malformed.
fn check_session_log_file(doctor_context: &DoctorContext) -> DoctorOutcome {
    match &doctor_context.session_log_file {
        Ok(Some(session_log_file)) => DoctorOutcome::build_success_outcome(format!(
            "this session writes {}",
            session_log_file.display()
        )),
        Ok(None) => DoctorOutcome::build_success_outcome(
            "not inside a koshi pane. Each session writes koshi-log-<session-id>.log in the log directory, and `koshi list-sessions` names the id"
                .to_string(),
        ),
        Err(in_session_error) => DoctorOutcome::build_warning_outcome(
            format!("the session's log file cannot be named: {in_session_error}"),
            "run `koshi doctor` from a shell koshi started, or unset KOSHI",
        ),
    }
}

/// Name the log file the router writes: `the router writes <path>`.
fn check_router_log_file(doctor_context: &DoctorContext) -> DoctorOutcome {
    DoctorOutcome::build_success_outcome(format!(
        "the router writes {}",
        doctor_context.router_log_file.display()
    ))
}

fn check_session_directory(doctor_context: &DoctorContext) -> DoctorOutcome {
    if let Some(shared_sessions_directory) = doctor_context.shared_sessions_directory.as_deref() {
        return DoctorOutcome::build_success_outcome(format!(
            "allow-other-users is on: sessions are also advertised in {}, which every user of this machine may reach",
            shared_sessions_directory.display()
        ));
    }
    let Some(runtime_directory) = doctor_context.runtime_directory.as_deref() else {
        return DoctorOutcome::build_success_outcome(
            "only you may reach your sessions".to_string(),
        );
    };
    let runtime_directory_description = match doctor_context.runtime_directory_mode {
        Some(directory_mode) => format!(
            "{} (mode {directory_mode:03o})",
            runtime_directory.display()
        ),
        None => runtime_directory.display().to_string(),
    };
    DoctorOutcome::build_success_outcome(format!(
        "sessions are advertised in {runtime_directory_description}, which only you may reach"
    ))
}

fn check_remote_access(doctor_context: &DoctorContext) -> DoctorOutcome {
    let remote_listen_description = match doctor_context.remote_listen_address {
        Some(remote_listen_address) => {
            format!("koshi.kdl names the remote listen address {remote_listen_address}")
        }
        None => "koshi.kdl names no remote listen address".to_string(),
    };
    match &doctor_context.standing_grant_count {
        Ok(standing_grant_count) => DoctorOutcome::build_success_outcome(format!(
            "{remote_listen_description}, and this machine holds {}",
            format_counted_noun(*standing_grant_count, "standing grant", "standing grants")
        )),
        Err(grant_read_error) => DoctorOutcome::build_warning_outcome(
            format!(
                "{remote_listen_description}, and the grants could not be read: {grant_read_error}"
            ),
            "make sure you own the koshi data directory",
        ),
    }
}

/// The remote listener check: where the running router listens and the
/// fingerprint of the certificate it presents, and whether `koshi.kdl` names
/// the address of the router.
///
/// A router that serves `0.0.0.0:7654` with the fingerprint `3f6a…` gives the
/// reason `"the router serves 0.0.0.0:7654 with the certificate fingerprint
/// sha256:3f6a…"`. A [`DoctorContext::remote_config_mismatch`] makes the row `warn`:
/// its facts follow the fingerprint, or stand alone while nothing listens, and
/// the help names the step that brings the router and the file together. A
/// running router that gave no remote access status makes the row `warn` with
/// [`build_unknown_remote_status_outcome`].
///
/// A [`DoctorContext::other_router_file_fact`] is the end of the reason. A row
/// that has no help of its own is then `warn`, with the help `to change the
/// remote port, edit `remote-listen` in <the router's file>, then run: koshi
/// invite`.
fn check_remote_listener(doctor_context: &DoctorContext) -> DoctorOutcome {
    let listener_outcome = check_remote_listen_address(doctor_context);
    let (
        Some(other_router_file_fact),
        RunningRouterRemoteStatus::Answered(RemoteAccessStatus {
            config_file_path: Some(router_config_file_path),
            ..
        }),
    ) = (
        &doctor_context.other_router_file_fact,
        &doctor_context.router_remote_status,
    )
    else {
        return listener_outcome;
    };
    let listener_help = listener_outcome.help.unwrap_or_else(|| {
        format!(
            "to change the remote port, edit `remote-listen` in {}, then run `koshi invite`",
            router_config_file_path.display()
        )
    });
    DoctorOutcome::build_warning_outcome(
        format!("{}; {other_router_file_fact}", listener_outcome.reason),
        &listener_help,
    )
}

/// The outcome of [`check_remote_listener`] for a router that reads the
/// `koshi.kdl` this koshi reads.
fn check_remote_listen_address(doctor_context: &DoctorContext) -> DoctorOutcome {
    let remote_access_status = match &doctor_context.router_remote_status {
        RunningRouterRemoteStatus::Answered(remote_access_status) => remote_access_status,
        RunningRouterRemoteStatus::NotRunning => {
            let not_listening_reason = "no router runs, so nothing is listening".to_string();
            return if find_missing_router_reason(doctor_context).is_some() {
                DoctorOutcome::build_warning_outcome(not_listening_reason, ROUTER_ROW_STEP)
            } else {
                DoctorOutcome::build_success_outcome(not_listening_reason)
            };
        }
        RunningRouterRemoteStatus::PreviousRelease | RunningRouterRemoteStatus::NoAnswer { .. } => {
            return build_unknown_remote_status_outcome()
        }
    };
    let serving_description = match (
        remote_access_status.remote_listen_address,
        remote_access_status.is_listening,
        &remote_access_status.certificate_fingerprint,
    ) {
        (Some(remote_listen_address), true, Some(certificate_fingerprint)) => Some(format!(
            "the router serves {remote_listen_address} with the certificate fingerprint {}",
            format_certificate_fingerprint(certificate_fingerprint)
        )),
        _ => None,
    };
    if let Some(config_mismatch) = &doctor_context.remote_config_mismatch {
        let mismatch_fact = output::render_config_mismatch_fact(
            config_mismatch,
            remote_access_status.remote_listen_address,
            remote_access_status.is_listening,
        );
        let mismatch_help = match config_mismatch {
            ConfigMismatch::FileChanged {
                remote_listen_setting: RemoteListenSetting::Address(_),
                ..
            } => "run `koshi invite`".to_string(),
            ConfigMismatch::FileChanged {
                config_file_path,
                remote_listen_setting: RemoteListenSetting::Invalid { .. },
            } => format!(
                "fix the problem in {}, then run `koshi invite`",
                config_file_path.display()
            ),
            ConfigMismatch::FileChanged {
                remote_listen_setting: RemoteListenSetting::Unset,
                ..
            }
            | ConfigMismatch::UnnamedRouterFile { .. } => "run `koshi restart-servers`".to_string(),
        };
        let mismatch_reason = match serving_description {
            Some(serving_description) => format!("{serving_description}. {mismatch_fact}"),
            None => mismatch_fact,
        };
        return DoctorOutcome::build_warning_outcome(mismatch_reason, &mismatch_help);
    }
    if let Some(serving_description) = serving_description {
        return match &remote_access_status.address_watch_error {
            Some(watch_error) => DoctorOutcome::build_warning_outcome(
                format!(
                    "{serving_description}. The port does not follow its address: {}",
                    sanitize_reported_text(watch_error)
                ),
                "run `koshi invite`",
            ),
            None => DoctorOutcome::build_success_outcome(serving_description),
        };
    }
    let Some(remote_listen_address) = remote_access_status.remote_listen_address else {
        return DoctorOutcome::build_success_outcome(
            "the router read no remote listen address when it started, so nothing is listening. `koshi invite` opens a port"
                .to_string(),
        );
    };
    if remote_access_status.is_listening {
        return DoctorOutcome::build_warning_outcome(
            format!(
                "the router serves {remote_listen_address} and names no certificate fingerprint"
            ),
            "run `koshi restart-servers`",
        );
    }
    if remote_access_status.is_remote_access_enabled {
        return build_closed_port_outcome(remote_listen_address, remote_access_status);
    }
    DoctorOutcome::build_success_outcome(format!(
        "remote access is off, so nothing is listening. `koshi invite` opens {remote_listen_address}"
    ))
}

/// The `warn` outcome of [`check_remote_listen_address`] for a router whose port
/// on `remote_listen_address` is closed while remote access is on: the
/// [`RemoteAccessStatus::closed_reason`], and the step that opens the port.
///
/// A port that waits for its address says so. Example: `192.0.2.20 is not an
/// address of this machine now; the port opens when it is`. A router that gives
/// no reason, such as a koshi 0.5.0 router, tried the port when it started.
fn build_closed_port_outcome(
    remote_listen_address: SocketAddr,
    remote_access_status: &RemoteAccessStatus,
) -> DoctorOutcome {
    let Some(closed_reason) = &remote_access_status.closed_reason else {
        return DoctorOutcome::build_warning_outcome(
            format!(
                "remote access is on, and nothing is listening on {remote_listen_address}: the \
                 router could not open it when it started"
            ),
            "run `koshi invite`",
        );
    };
    let closed_fact =
        sanitize_reported_text(&closed_reason.format_with_address(remote_listen_address));
    match (closed_reason, &remote_access_status.address_watch_error) {
        (RemotePortClosedReason::AddressAbsent, None) => DoctorOutcome::build_warning_outcome(
            format!("{closed_fact}. The port opens when it is"),
            &format!(
                "turn on the network that has this address. Tailscale in userspace mode never gives it to the machine. Then set remote-listen to 127.0.0.1:{} and run `koshi invite`",
                remote_listen_address.port()
            ),
        ),
        (RemotePortClosedReason::AddressAbsent, Some(watch_error)) => {
            DoctorOutcome::build_warning_outcome(
                format!(
                    "{closed_fact}, and the port does not follow it: {}",
                    sanitize_reported_text(watch_error)
                ),
                "turn on the network that has this address, then run `koshi invite`",
            )
        }
        (RemotePortClosedReason::AddressNotNamed, _) => {
            DoctorOutcome::build_warning_outcome(closed_fact, "run `koshi invite`")
        }
        (RemotePortClosedReason::OpenFailed { .. }, _) => {
            DoctorOutcome::build_warning_outcome(closed_fact, "fix that, then run `koshi invite`")
        }
    }
}

fn check_remote_connections(doctor_context: &DoctorContext) -> DoctorOutcome {
    match &doctor_context.router_remote_status {
        RunningRouterRemoteStatus::Answered(remote_access_status) => {
            DoctorOutcome::build_success_outcome(format!(
                "this machine holds {} from another machine",
                format_counted_noun(
                    remote_access_status.remote_connection_count as usize,
                    "open connection",
                    "open connections"
                )
            ))
        }
        RunningRouterRemoteStatus::NotRunning => DoctorOutcome::build_success_outcome(
            "no router runs, so nothing from another machine is connected".to_string(),
        ),
        RunningRouterRemoteStatus::PreviousRelease | RunningRouterRemoteStatus::NoAnswer { .. } => {
            build_unknown_remote_status_outcome()
        }
    }
}

/// The help of a remote row that the router row explains.
const ROUTER_ROW_STEP: &str = "follow the router row's help, then run `koshi doctor`";

/// The `warn` answer of a remote row when the running router gave no remote
/// access status: the reason `the running router did not answer, so this is
/// not known`, and help that points at the router row.
fn build_unknown_remote_status_outcome() -> DoctorOutcome {
    DoctorOutcome::build_warning_outcome(
        "the running router did not answer, so this is not known".to_string(),
        ROUTER_ROW_STEP,
    )
}

/// What state the runtime directory `runtime_directory` is in, with
/// `runtime_directory_mode` its permission bits and `None` where they are not
/// known.
///
/// Ok when `runtime_directory` holds mode 700, when `runtime_directory_mode` is
/// `None`, and when `runtime_directory` is not there yet and koshi can create
/// it. Fail when `runtime_directory` cannot be read, when
/// `runtime_directory_mode` is anything other than 700, and when
/// `runtime_directory` is not there and koshi cannot create it.
fn inspect_runtime_directory(
    runtime_directory: &Path,
    runtime_directory_mode: Option<u32>,
) -> DoctorOutcome {
    let displayed_path = runtime_directory.display();
    if !runtime_directory.exists() {
        return build_absent_directory_outcome(runtime_directory, "when a session starts");
    }
    if let Err(runtime_directory_error) = std::fs::read_dir(runtime_directory) {
        return DoctorOutcome::build_failure_outcome(
            format!("{displayed_path} cannot be read: {runtime_directory_error}"),
            &format!("make sure you own {displayed_path}"),
        );
    }
    if let Some(permission_mode) = runtime_directory_mode {
        if permission_mode != 0o700 {
            return DoctorOutcome::build_failure_outcome(
                format!(
                    "{displayed_path} has mode {permission_mode:03o}. koshi serves a session socket only from a directory with mode 700"
                ),
                &format!("run `chmod 700 {displayed_path}`"),
            );
        }
    }
    DoctorOutcome::build_success_outcome(format!("{displayed_path} is ready"))
}

/// `runtime_directory_rule` in words, holding no newline:
/// [`RuntimeDirectoryRule::EnvironmentVariable`] gives `"KOSHI_RUNTIME_DIR names it"`.
fn format_runtime_directory_rule(runtime_directory_rule: RuntimeDirectoryRule) -> &'static str {
    match runtime_directory_rule {
        RuntimeDirectoryRule::EnvironmentVariable => "KOSHI_RUNTIME_DIR names it",
        RuntimeDirectoryRule::UserId => "koshi names it after your user id",
        RuntimeDirectoryRule::DataDirectory => {
            "koshi puts it under your application data directory"
        }
    }
}

/// The answer for a directory koshi makes for itself that is not there yet.
///
/// `creation_event` names the moment koshi makes it, such as `"when a session
/// starts"`.
///
/// Ok when a directory can be made at `directory_path`, naming what it goes under. Fail
/// naming what stops it: `directory_path` itself when that name is taken, else
/// the closest name above it that takes nothing new.
fn build_absent_directory_outcome(directory_path: &Path, creation_event: &str) -> DoctorOutcome {
    let displayed_path = directory_path.display();
    match find_nearest_existing_path(directory_path) {
        Some((existing_path, true)) => DoctorOutcome::build_success_outcome(format!(
            "{displayed_path} does not exist yet. koshi creates it under {} {creation_event}",
            existing_path.display()
        )),
        Some((existing_path, false)) if existing_path == directory_path => DoctorOutcome::build_failure_outcome(
            format!("{displayed_path} is a name koshi cannot make a directory at"),
            &format!("remove {displayed_path}, or point it at a directory"),
        ),
        Some((existing_path, false)) => DoctorOutcome::build_failure_outcome(
            format!(
                "{displayed_path} does not exist and koshi cannot create it: nothing new can be written in {}",
                existing_path.display()
            ),
            &format!("make sure you can write in {}", existing_path.display()),
        ),
        None => DoctorOutcome::build_failure_outcome(
            format!("{displayed_path} does not exist and no name above it does either"),
            &format!("make sure a directory above {displayed_path} exists"),
        ),
    }
}

/// The closest name at or above `directory_path` that is already there, and whether a
/// new directory can be made inside it. `None` when neither `directory_path` nor
/// anything above `directory_path` is there.
///
/// Each name is read without following it, so a symbolic link pointing
/// nowhere counts as being there, and `directory_path` itself is read first. The second
/// value comes from making a directory inside that name and removing it
/// again.
///
/// `/tmp/koshi-501` with `/tmp` present and writable gives
/// `Some(("/tmp", true))`. `/tmp/parent/koshi` where `koshi` points nowhere
/// gives `Some(("/tmp/parent/koshi", false))`.
fn find_nearest_existing_path(directory_path: &Path) -> Option<(PathBuf, bool)> {
    let existing_path = directory_path
        .ancestors()
        .find(|ancestor_path| std::fs::symlink_metadata(ancestor_path).is_ok())?;
    let can_create_child_directory = tempfile::TempDir::new_in(existing_path).is_ok();
    Some((existing_path.to_path_buf(), can_create_child_directory))
}

/// What this machine can do with a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgramAvailability {
    /// A regular file this machine can run.
    Runnable,
    /// A regular file carrying no execute bit. Unix only: on Windows a
    /// regular file is always [`ProgramAvailability::Runnable`].
    NotExecutable,
    /// No regular file of that name.
    Missing,
}

/// What `program_path` is: [`ProgramAvailability::Missing`] when it is absent or is not
/// a regular file, [`ProgramAvailability::NotExecutable`] when it is a regular
/// file this user may not run, else [`ProgramAvailability::Runnable`]. On Unix,
/// `koshi_host::execute_permission::can_user_execute` says whether this user
/// may run it.
///
/// `/bin/zsh` at mode `755` is `Runnable`. The same file at mode `644` is
/// `NotExecutable`, and so is a file at mode `011` this user owns, whose
/// group and other bits do not apply to its owner.
fn inspect_program_file(program_path: &Path) -> ProgramAvailability {
    let Ok(program_file_metadata) = std::fs::metadata(program_path) else {
        return ProgramAvailability::Missing;
    };
    if !program_file_metadata.is_file() {
        return ProgramAvailability::Missing;
    }
    #[cfg(unix)]
    if !koshi_host::execute_permission::can_user_execute(program_path) {
        return ProgramAvailability::NotExecutable;
    }
    ProgramAvailability::Runnable
}

/// What this machine can do with `program`: the path itself when it holds
/// a directory, else each `PATH` entry in order.
///
/// A `PATH` search answers [`ProgramAvailability::Runnable`] on the first runnable
/// match, and [`ProgramAvailability::NotExecutable`] only when some entry held a
/// regular file and none held a runnable one. `("/bin/zsh", _)` reads `/bin/zsh`;
/// `("cmd.exe", "C:\\Windows\\System32")` reads
/// `C:\Windows\System32\cmd.exe`.
fn inspect_program(program: &Path, path_entries: Option<&OsString>) -> ProgramAvailability {
    if program
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return inspect_program_file(program);
    }
    let Some(path_entries) = path_entries else {
        return ProgramAvailability::Missing;
    };
    let mut has_non_executable_file = false;
    for path_directory in std::env::split_paths(path_entries) {
        match inspect_program_file(&path_directory.join(program)) {
            ProgramAvailability::Runnable => return ProgramAvailability::Runnable,
            ProgramAvailability::NotExecutable => has_non_executable_file = true,
            ProgramAvailability::Missing => {}
        }
    }
    if has_non_executable_file {
        ProgramAvailability::NotExecutable
    } else {
        ProgramAvailability::Missing
    }
}

/// The permission bits of `directory_path` on Unix, `None` on Windows and when `directory_path`
/// cannot be read.
///
/// Masks with `0o777`, the same mask
/// [`koshi_ipc::validate::validate_socket_address`] applies before a socket
/// binds, so the setuid, setgid and sticky bits are left out. `0o755` reads
/// back as `0o755`; a sticky `0o1700` reads back as `0o700`.
fn read_directory_mode(directory_path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::metadata(directory_path)
            .ok()
            .map(|directory_metadata| directory_metadata.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = directory_path;
        None
    }
}

/// How many grants in `token_store` still stand at `current_time`: not revoked,
/// and either never expiring or expiring after `current_time`.
fn count_standing_grants(token_store: &TokenStore, current_time: SystemTime) -> usize {
    token_store
        .token_records
        .iter()
        .filter(|token_record| {
            token_record.revoked_at.is_none()
                && token_record
                    .expires_at
                    .is_none_or(|expiration_time| expiration_time > current_time)
        })
        .count()
}

/// `message_text` with every newline and carriage return replaced by one space.
///
/// `"bad\nfile"` gives `"bad file"`; `"bad\r\nfile"` gives `"bad  file"`.
fn format_single_line(message_text: String) -> String {
    if !message_text.contains(['\n', '\r']) {
        return message_text;
    }
    message_text.replace(['\n', '\r'], " ")
}

/// The autostart check: whether the registration of `koshi autostart` names
/// the program this koshi runs.
///
/// Nothing registered is `ok`. A named program that is gone, or that is another
/// file than this koshi, is `fail`. A system that cannot say is `warn`.
fn check_autostart(doctor_context: &DoctorContext) -> DoctorOutcome {
    const REGISTER_AGAIN: &str = "run `koshi autostart on`";
    let registered_program = match &doctor_context.autostart_program {
        None => {
            return DoctorOutcome::build_success_outcome(
                "koshi is not registered to start with this machine".to_string(),
            )
        }
        Some(Err(query_error)) => {
            return DoctorOutcome::build_warning_outcome(
                format!("the registration cannot be read: {query_error}"),
                "run `koshi autostart status`",
            )
        }
        Some(Ok(registered_program)) => registered_program,
    };
    let registered_text = sanitize_reported_text(&registered_program.to_string_lossy());
    let Ok(registered_file) = std::fs::canonicalize(registered_program) else {
        return DoctorOutcome::build_failure_outcome(
            format!("the registration names {registered_text}, which is gone"),
            REGISTER_AGAIN,
        );
    };
    let is_this_koshi = doctor_context
        .program_path
        .as_deref()
        .and_then(|program_path| std::fs::canonicalize(program_path).ok())
        .is_some_and(|program_file| program_file == registered_file);
    if !is_this_koshi {
        return DoctorOutcome::build_failure_outcome(
            format!("the registration names {registered_text}, which is not this koshi"),
            REGISTER_AGAIN,
        );
    }
    DoctorOutcome::build_success_outcome(format!("registered for {registered_text}"))
}

/// The uploads check: how many finished and unfinished uploads this machine
/// holds, their sizes, and how long each finished one stays.
///
/// The finished folders follow `upload-cleanup-days`. The unfinished ones
/// follow [`STAGING_FOLDER_LIFETIME_DURATION`].
///
/// 14 finished folders of 312 MB, 2 unfinished folders of 12 MB, and
/// `upload-cleanup-days 30` give the reason `14 folders, 312 MB; each is
/// deleted 30 days after it arrived. 2 unfinished (12 MB), each deleted 1 day
/// after it started unless an upload is sending to it`.
fn check_uploads(doctor_context: &DoctorContext) -> DoctorOutcome {
    let Some(upload_folders) = &doctor_context.upload_folders else {
        return build_no_home_directory_outcome("uploads");
    };
    let upload_folders = match upload_folders {
        Ok(upload_folders) => upload_folders,
        Err(measure_error) => {
            return DoctorOutcome::build_warning_outcome(
                format!("the uploads folder could not be read: {measure_error}"),
                "make sure you own the koshi state directory",
            );
        }
    };
    let cleanup_description = match doctor_context.upload_cleanup_days {
        Some(upload_cleanup_days) => format!(
            "each is deleted {} after it arrived",
            format_counted_noun(upload_cleanup_days as usize, "day", "days")
        ),
        None => "each is kept until you delete it".to_string(),
    };
    let unfinished_description = if upload_folders.unfinished_folder_count > 0 {
        let staging_lifetime_day_count =
            (STAGING_FOLDER_LIFETIME_DURATION.as_secs() / (24 * 60 * 60)) as usize;
        format!(
            ". {} unfinished ({}), each deleted {} after it started unless an upload is sending to it",
            upload_folders.unfinished_folder_count,
            format_byte_count(upload_folders.unfinished_byte_count),
            format_counted_noun(staging_lifetime_day_count, "day", "days")
        )
    } else {
        String::new()
    };
    DoctorOutcome::build_success_outcome(format!(
        "{}, {}; {cleanup_description}{unfinished_description}",
        format_counted_noun(upload_folders.finished_folder_count, "folder", "folders"),
        format_byte_count(upload_folders.finished_byte_count)
    ))
}

/// The session folder check, on Linux: whether `PATH` holds a `fusermount3`
/// that this user can run. `koshi folder` mounts with it.
#[cfg(any(target_os = "linux", all(unix, test)))]
fn check_session_folder(doctor_context: &DoctorContext) -> DoctorOutcome {
    match inspect_program(
        Path::new("fusermount3"),
        doctor_context.path_entries.as_ref(),
    ) {
        ProgramAvailability::Runnable => DoctorOutcome::build_success_outcome(
            "fusermount3 is here, so `koshi folder` can show the folder of a server".to_string(),
        ),
        ProgramAvailability::NotExecutable | ProgramAvailability::Missing => {
            DoctorOutcome::build_warning_outcome(
                "this machine has no fusermount3 that you can run, so `koshi folder` shows no folder"
                    .to_string(),
                "install fuse3",
            )
        }
    }
}

/// The names of the saved servers in the store under `data_directory` whose
/// session folder state holds an edit that the server does not have
/// ([`has_saved_server_stored_edits`]), in store order.
///
/// # Errors
/// The text of a store that cannot be read.
fn list_stored_edit_server_names(data_directory: &Path) -> Result<Vec<String>, String> {
    let server_store =
        koshi_link::remote_client::load_saved_server_store_from_directory(data_directory)
            .map_err(|load_error| load_error.to_string())?;
    Ok(server_store
        .saved_servers
        .iter()
        .filter(|saved_server| has_saved_server_stored_edits(data_directory, saved_server))
        .map(|saved_server| saved_server.get_server_reference().to_string())
        .collect())
}

/// The session folder edits check, as rows:
///
/// - A running router that counts waiting edits gives one warning per mounted
///   folder that holds them, such as the reason `31 edits wait for desk` with
///   the help `attach a terminal to desk. It shows a card for them`.
/// - With no router running, one warning per saved server whose session folder
///   state holds an edit, such as the reason `edits wait for desk, and no router
///   runs to send them` with the help `run \`koshi folder desk\``. A store that
///   cannot be read gives one warning that names the read error.
/// - With no waiting edit, one row: `no edit waits in a session folder`.
/// - A router that gave no status gives the warning of
///   [`build_unknown_remote_status_outcome`]. A router from an older koshi,
///   which counts no waiting edit, gives the reason `the running router is from
///   an older koshi, so this is not known`.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn check_session_folder_edits(doctor_context: &DoctorContext) -> Vec<DoctorOutcome> {
    let no_waiting_edit_outcome =
        || DoctorOutcome::build_success_outcome("no edit waits in a session folder".to_string());
    match &doctor_context.router_remote_status {
        RunningRouterRemoteStatus::Answered(RemoteAccessStatus {
            waiting_edit_counts: None,
            ..
        }) => vec![DoctorOutcome::build_warning_outcome(
            "the running router is from an older koshi, so this is not known".to_string(),
            ROUTER_ROW_STEP,
        )],
        RunningRouterRemoteStatus::Answered(RemoteAccessStatus {
            waiting_edit_counts: Some(waiting_edit_counts),
            ..
        }) => {
            if waiting_edit_counts.is_empty() {
                return vec![no_waiting_edit_outcome()];
            }
            waiting_edit_counts
                .iter()
                .map(|folder_waiting_edit_count| {
                    let folder_name = sanitize_reported_text(&folder_waiting_edit_count.folder_name);
                    let (waiting_edit_reason, waiting_edit_reference) =
                        match folder_waiting_edit_count.waiting_edit_count {
                            1 => (format!("1 edit waits for {folder_name}"), "it"),
                            waiting_edit_count => (
                                format!("{waiting_edit_count} edits wait for {folder_name}"),
                                "them",
                            ),
                        };
                    DoctorOutcome::build_warning_outcome(
                        waiting_edit_reason,
                        &format!(
                            "attach a terminal to {folder_name}. It shows a card for {waiting_edit_reference}"
                        ),
                    )
                })
                .collect()
        }
        RunningRouterRemoteStatus::NotRunning => match &doctor_context.stored_edit_server_names {
            Ok(server_names) if server_names.is_empty() => vec![no_waiting_edit_outcome()],
            Ok(server_names) => server_names
                .iter()
                .map(|server_name| {
                    let server_name = sanitize_reported_text(server_name);
                    DoctorOutcome::build_warning_outcome(
                        format!("edits wait for {server_name}, and no router runs to send them"),
                        &format!("run `koshi folder {server_name}`"),
                    )
                })
                .collect(),
            Err(load_error) => vec![DoctorOutcome::build_warning_outcome(
                format!(
                    "the saved servers could not be read, so the waiting edits are not known: {}",
                    sanitize_reported_text(load_error)
                ),
                "fix that, then run `koshi doctor`",
            )],
        },
        RunningRouterRemoteStatus::PreviousRelease | RunningRouterRemoteStatus::NoAnswer { .. } => {
            vec![build_unknown_remote_status_outcome()]
        }
    }
}

/// The terminal focus check: `this machine reports no home directory, so there
/// is no client to check` with no census, `no client is attached` with no attached client,
/// `every attached client reports its terminal focus` when each reports
/// `Focused` or `Unfocused`, and one warning per client that reports
/// `Unreported`, naming its session. A listing that some sessions did not
/// answer, or whose paths could not be read, adds one warning with no help
/// that counts them, as [`list_unchecked_client_clauses`] words it.
///
/// Example: `bob` at color index `1` in session `work` sends no focus
/// reports, and gives the reason `bob (2) in session work sends no focus
/// reports, so the pane it shows can be marked waiting; in tmux: set -g
/// focus-events on`.
fn check_terminal_focus(doctor_context: &DoctorContext) -> Vec<DoctorOutcome> {
    let Some(attached_client_census) = &doctor_context.attached_clients else {
        return vec![DoctorOutcome::build_success_outcome(
            "this machine reports no home directory, so there is no client to check".to_string(),
        )];
    };
    let mut focus_outcomes: Vec<DoctorOutcome> = attached_client_census
        .session_clients
        .iter()
        .filter(|(_, client_discovery)| {
            client_discovery.terminal_focus == TerminalFocus::Unreported
        })
        .map(|(session_name, client_discovery)| DoctorOutcome {
            verdict: Verdict::Warn,
            reason: format_single_line(format!(
                "{} ({}) in session {} sends no focus reports, so the pane it shows can be marked waiting. In tmux, run `set -g focus-events on`",
                sanitize_reported_text(&client_discovery.label),
                compute_client_number(client_discovery.color_index),
                sanitize_reported_text(session_name),
            )),
            help: None,
            detail: None,
        })
        .collect();
    let unchecked_clauses = list_unchecked_client_clauses(
        attached_client_census.unasked_session_count,
        attached_client_census.unread_path_count,
    );
    if !unchecked_clauses.is_empty() {
        focus_outcomes.push(DoctorOutcome {
            verdict: Verdict::Warn,
            reason: unchecked_clauses.join("; "),
            help: None,
            detail: None,
        });
    }
    if !focus_outcomes.is_empty() {
        return focus_outcomes;
    }
    if attached_client_census.session_clients.is_empty() {
        return vec![DoctorOutcome::build_success_outcome(
            "no client is attached".to_string(),
        )];
    }
    vec![DoctorOutcome::build_success_outcome(
        "every attached client reports its terminal focus".to_string(),
    )]
}

/// What a census that did not see every session left unchecked, one clause
/// per kind of gap. Each count is singular only at exactly 1, and a count of
/// 0 gives no clause.
///
/// `(1, 0)` gives `["1 running session did not answer, so the clients
/// attached to it were not checked"]`. `(0, 2)` gives `["2 paths could not
/// be read, so the sessions under them and their clients were not
/// checked"]`.
fn list_unchecked_client_clauses(
    unasked_session_count: usize,
    unread_path_count: usize,
) -> Vec<String> {
    let mut unchecked_clauses = Vec::new();
    if unasked_session_count > 0 {
        unchecked_clauses.push(format!(
            "{} did not answer, so the clients attached to {} were not checked",
            format_counted_noun(unasked_session_count, "running session", "running sessions"),
            select_object_pronoun(unasked_session_count),
        ));
    }
    if unread_path_count > 0 {
        unchecked_clauses.push(format!(
            "{}, so the sessions under {} and their clients were not checked",
            discovery::format_unread_path_count(unread_path_count),
            select_object_pronoun(unread_path_count),
        ));
    }
    unchecked_clauses
}

/// `"it"` for a quantity of exactly 1, and `"them"` for every other
/// quantity.
fn select_object_pronoun(quantity: usize) -> &'static str {
    if quantity == 1 {
        "it"
    } else {
        "them"
    }
}

/// The answer a check gives when this machine reports no home directory, so
/// the directory it is about has no location at all. `"config"` gives the
/// reason `"this machine reports no home directory, so koshi finds no config
/// directory"`.
fn build_no_home_directory_outcome(directory_kind: &str) -> DoctorOutcome {
    DoctorOutcome::build_failure_outcome(
        format!(
            "this machine reports no home directory, so koshi finds no {directory_kind} directory"
        ),
        "give this user a home directory",
    )
}

#[cfg(test)]
mod tests;
