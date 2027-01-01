//! `koshi autostart`: register the router to start with the machine, and run
//! the registered program.
//!
//! | System | What `on` registers | When koshi starts |
//! |---|---|---|
//! | Linux with systemd | the user unit `koshi-router.service`, and lingering | with the machine |
//! | macOS | a LaunchAgent in `~/Library/LaunchAgents` | at login |
//! | Windows | a task of the Task Scheduler for this account | at login |
//! | Linux with no systemd | nothing; the message names the command | — |
//!
//! Every system command goes through one function that the caller gives, and
//! every file goes under the folders that the caller names.

use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use koshi_config::layer::PartialKoshiConfig;
#[cfg(unix)]
use koshi_core::event::RejectReason;
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::remote_state::is_remote_access_enabled;
use koshi_link::error::CliError;
use koshi_link::in_session::{remove_pane_variables, InSessionContext};
use koshi_link::ipc_client;
use koshi_observability::logging::LogFileOwner;

use crate::cli::AutostartCommand;
use crate::{prompt, remote_access, updater};

#[cfg(test)]
mod tests;

/// The name of the systemd user unit.
const SYSTEMD_UNIT_NAME: &str = "koshi-router.service";

/// The line of the unit file that says that `koshi autostart on` turned
/// lingering on. systemd reads no key that starts with `X-`.
const LINGERING_MARK_LINE: &str = "X-KoshiStartedLingering=yes";

/// The label of the LaunchAgent, and the stem of its file name.
const LAUNCH_AGENT_LABEL: &str = "io.github.gohyuhan.koshi.router";

/// The file in the data directory that holds the XML of the Windows task.
const TASK_FILE_NAME: &str = "autostart-task.xml";

/// The variables of the asking command that the unit and the LaunchAgent hand
/// to the router.
const ROUTER_VARIABLE_NAMES: [&str; 8] = [
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "KOSHI_RUNTIME_DIR",
];

/// The exit code of a Task Scheduler script for a task that is not there.
const TASK_MISSING_EXIT_CODE: i32 = 3;

/// The exit code of a Task Scheduler script that the system refused for the
/// rights of the caller.
const TASK_DENIED_EXIT_CODE: i32 = 5;

/// What a person on macOS and Windows reads after `on` and `status`.
const LOGIN_NOTE: &str = "After a restart, no other machine can connect until you log in.";

/// What `on` adds while remote access is off.
const REMOTE_OFF_NOTE: &str = "No other machine can connect until `koshi invite` opens the port.";

/// The system that starts programs on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitSystem {
    /// Linux with systemd.
    Systemd,
    /// macOS.
    Launchd,
    /// Windows.
    TaskScheduler,
    /// A Linux or another Unix with no systemd, such as a container.
    Unmanaged,
}

/// What one system command gave.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandOutput {
    /// The exit code, or `None` for a command that a signal ended.
    exit_code: Option<i32>,
    /// What it wrote on standard output.
    stdout: String,
    /// What it wrote on standard error.
    stderr: String,
}

/// Runs one system command: the program name and its arguments.
type RunCommand<'a> = dyn FnMut(&str, &[&str]) -> io::Result<CommandOutput> + 'a;

/// The facts about this machine and this koshi that a registration holds.
#[derive(Debug, Clone)]
struct AutostartHost {
    /// The system that starts programs.
    init_system: InitSystem,
    /// The home folder of the account.
    home_directory: PathBuf,
    /// The koshi data directory.
    data_directory: PathBuf,
    /// The runtime directory the registered router serves.
    runtime_directory: PathBuf,
    /// The program path to register.
    program_path: PathBuf,
    /// The user id of the account. `0` on Windows.
    user_id: u32,
    /// `DOMAIN\user` on Windows, and empty on every other system.
    account_name: String,
    /// The variables of [`ROUTER_VARIABLE_NAMES`] that are set.
    router_variables: Vec<(String, std::ffi::OsString)>,
}

/// What the system says about the registration.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AutostartState {
    /// Nothing is registered.
    Off,
    /// The system starts the router.
    On {
        /// The registered program path.
        program_path: PathBuf,
        /// Whether the system starts it before anyone logs in.
        starts_before_login: bool,
    },
    /// Something is registered, and the system does not start it.
    Partial {
        /// The registered program path, when it can be read.
        program_path: Option<PathBuf>,
        /// What stops the system, with no closing period.
        problem: String,
    },
}

/// The program that `koshi serve-router --autostart` runs, as
/// [`koshi_daemon::autostart`] states. `serve_router` runs the router in this
/// process.
///
/// # Errors
/// The failure of the router, and of a router process or an end log that
/// cannot be read.
pub fn run_autostarted_program(
    runtime_directory: &Path,
    registration_file: Option<&Path>,
    app_config_layer: Option<&PartialKoshiConfig>,
    #[cfg_attr(windows, allow(unused_variables, unused_mut))] mut serve_router: impl FnMut() -> Result<
        (),
        String,
    >,
) -> Result<(), String> {
    let _ = koshi_observability::logging::initialize_tracing(
        koshi_link::config::build_logging_parameters(app_config_layer, LogFileOwner::Router),
    );
    #[cfg(windows)]
    {
        koshi_daemon::autostart::supervise_router(runtime_directory, registration_file, || {
            koshi_link::router_client::start_router(runtime_directory)
                .map(|_router_version| ())
                .map_err(|start_error| io::Error::other(start_error.to_string()))
        })
        .map_err(|watch_error| watch_error.to_string())
    }
    #[cfg(unix)]
    {
        loop {
            match koshi_daemon::autostart::serve_autostarted_router(
                runtime_directory,
                registration_file,
                &mut serve_router,
            )? {
                koshi_daemon::autostart::AutostartOutcome::End => return Ok(()),
                koshi_daemon::autostart::AutostartOutcome::StartProgramAgain => {
                    let exec_error = match koshi_host::program_path::resolve_program_path() {
                        Ok(program_path) => koshi_link::process::exec_and_keep_ignoring_sigpipe(
                            koshi_host::open_file_limit::restore_open_file_limit_in_child(
                                &mut std::process::Command::new(program_path),
                            )
                            .args(std::env::args_os().skip(1)),
                        ),
                        Err(path_error) => path_error,
                    };
                    // The next turn runs the router in this program.
                    tracing::warn!(%exec_error, "the program could not be started again");
                }
            }
        }
    }
}

/// Run `koshi autostart`. `in_session_context` is the pane this koshi runs in,
/// or `None` outside every pane.
///
/// # Errors
/// [`CliError::CommandRejected`] as root and in a pane that someone on another
/// machine sees. [`CliError::Runtime`] when the system cannot be asked or
/// refuses a step, and when `on` has no terminal and no `--yes`.
pub fn run_autostart_command(
    command: &AutostartCommand,
    in_session_context: Option<&InSessionContext>,
) -> Result<(), CliError> {
    #[cfg(unix)]
    if koshi_paths::get_effective_user_id() == 0 {
        return Err(CliError::CommandRejected {
            reason: RejectReason::Unauthorized,
            help: Some(
                "`koshi autostart` registers koshi for one account, and you run it as root. Run \
                 it as that account"
                    .to_string(),
            ),
        });
    }
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(
        in_session_context,
        &runtime_directory,
        "koshi autostart",
    )?;
    let host = find_current_host(runtime_directory).map_err(build_runtime_error)?;
    let report = &mut |line: &str| println!("{line}");
    let outcome = match command {
        AutostartCommand::On { is_confirmed } => turn_on(
            &host,
            &mut run_system_command,
            *is_confirmed,
            prompt::read_default_yes_answer,
            is_remote_access_enabled(&host.data_directory),
            report,
        ),
        AutostartCommand::Off => turn_off(&host, &mut run_system_command, report),
        AutostartCommand::Status => {
            read_autostart_state(&host, &mut run_system_command).map(|autostart_state| {
                report(&render_status(&host, &autostart_state));
            })
        }
    };
    outcome.map_err(build_runtime_error)
}

/// The registered program path, for `koshi doctor`. `None` when nothing is
/// registered, and `Some(Err)` with the reason when the system cannot say.
#[must_use]
pub(crate) fn find_registered_program() -> Option<Result<PathBuf, String>> {
    let host = find_current_host(koshi_paths::resolve_runtime_directory()?).ok()?;
    let has_registration_file = find_registration_file_path(&host)?.exists();
    // The unit and the LaunchAgent are their files: with none, no system
    // command runs. A Windows task stays without its file.
    if !has_registration_file && host.init_system != InitSystem::TaskScheduler {
        return None;
    }
    match read_autostart_state(&host, &mut run_system_command) {
        Ok(AutostartState::Off) => None,
        Ok(
            AutostartState::On { program_path, .. }
            | AutostartState::Partial {
                program_path: Some(program_path),
                ..
            },
        ) => Some(Ok(program_path)),
        Ok(AutostartState::Partial { problem, .. }) => Some(Err(problem)),
        Err(query_error) => has_registration_file.then_some(Err(query_error)),
    }
}

/// A failure of `koshi autostart` that says `detail`.
fn build_runtime_error(detail: String) -> CliError {
    CliError::Runtime { detail }
}

/// Run `program` with `arguments`, with no input, and collect what it writes.
fn run_system_command(program: &str, arguments: &[&str]) -> io::Result<CommandOutput> {
    let command_output = std::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .output()?;
    Ok(CommandOutput {
        exit_code: command_output.status.code(),
        stdout: String::from_utf8_lossy(&command_output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&command_output.stderr).into_owned(),
    })
}

/// The facts of this machine, for a router that serves `runtime_directory`.
fn find_current_host(runtime_directory: PathBuf) -> Result<AutostartHost, String> {
    let init_system = if cfg!(windows) {
        InitSystem::TaskScheduler
    } else if cfg!(target_os = "macos") {
        InitSystem::Launchd
    } else if Path::new("/run/systemd/system").is_dir() {
        // The test that sd_booted(3) makes.
        InitSystem::Systemd
    } else {
        InitSystem::Unmanaged
    };
    let program_path = koshi_host::program_path::resolve_program_path()
        .map_err(|path_error| format!("the path of this koshi could not be read: {path_error}"))?;
    let account_name = if cfg!(windows) {
        match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(domain), Ok(user)) => format!("{domain}\\{user}"),
            _ => return Err("USERDOMAIN and USERNAME do not name this account".to_string()),
        }
    } else {
        String::new()
    };
    #[cfg(unix)]
    let user_id = koshi_paths::get_effective_user_id();
    #[cfg(not(unix))]
    let user_id = 0;
    let router_variables = remove_pane_variables(std::env::vars_os(), &runtime_directory)
        .into_iter()
        .filter_map(|(variable_name, variable_value)| {
            let variable_name = variable_name.into_string().ok()?;
            ROUTER_VARIABLE_NAMES
                .contains(&variable_name.as_str())
                .then_some((variable_name, variable_value))
        })
        .collect();
    Ok(AutostartHost {
        init_system,
        home_directory: std::env::home_dir().ok_or("this account has no home folder")?,
        data_directory: koshi_paths::resolve_data_directory()
            .ok_or("this account has no data folder")?,
        runtime_directory,
        program_path: updater::find_update_surviving_path(&program_path),
        user_id,
        account_name,
        router_variables,
    })
}

/// The file that registers the router, or `None` on a system that koshi
/// registers nothing with.
fn find_registration_file_path(host: &AutostartHost) -> Option<PathBuf> {
    match host.init_system {
        InitSystem::Systemd => Some(
            host.home_directory
                .join(".config/systemd/user")
                .join(SYSTEMD_UNIT_NAME),
        ),
        InitSystem::Launchd => Some(
            host.home_directory
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
        ),
        InitSystem::TaskScheduler => Some(host.data_directory.join(TASK_FILE_NAME)),
        InitSystem::Unmanaged => None,
    }
}

/// `text` as a registration can hold it.
///
/// # Errors
/// A sentence naming `text` when it is not UTF-8 or holds a control character,
/// a newline included. On Windows also when it holds `%` or `$(`, which the
/// Task Scheduler replaces.
fn check_registrable_text(init_system: InitSystem, text: &std::ffi::OsStr) -> Result<&str, String> {
    let refused = |reason: &str| {
        Err(format!(
            "koshi cannot register {:?}: it {reason}",
            text.to_string_lossy()
        ))
    };
    let Some(utf8_text) = text.to_str() else {
        return refused("is not UTF-8");
    };
    if utf8_text.chars().any(char::is_control) {
        return refused("holds a control character, such as a newline");
    }
    if init_system == InitSystem::TaskScheduler
        && (utf8_text.contains('%') || utf8_text.contains("$("))
    {
        return refused("holds % or $(, which the Task Scheduler replaces");
    }
    Ok(utf8_text)
}

/// The command the system runs: the program path, then its arguments.
///
/// # Errors
/// As [`check_registrable_text`] states.
fn build_router_arguments(host: &AutostartHost) -> Result<Vec<String>, String> {
    let checked = |path: &Path| {
        check_registrable_text(host.init_system, path.as_os_str()).map(str::to_string)
    };
    let mut arguments = vec![
        checked(&host.program_path)?,
        "serve-router".to_string(),
        "--runtime-dir".to_string(),
        checked(&host.runtime_directory)?,
        "--wait-for-lock".to_string(),
        "--autostart".to_string(),
    ];
    if let Some(registration_file) = find_registration_file_path(host) {
        arguments.push("--registration-file".to_string());
        arguments.push(checked(&registration_file)?);
    }
    Ok(arguments)
}

/// `text` between double quotes, as systemd.syntax(7) reads it back, with
/// each `%` written as `%%`, which systemd reads as one `%`.
fn quote_systemd_word(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

/// `text` as XML element content.
fn escape_xml_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `argument` between double quotes, as a Windows program reads its command
/// line back. `argument` holds no `"`, which no Windows path holds.
fn quote_windows_argument(argument: &str) -> String {
    let trailing_backslash_count = argument.len() - argument.trim_end_matches('\\').len();
    format!("\"{argument}{}\"", "\\".repeat(trailing_backslash_count))
}

/// The part of the registration that names the command: the `ExecStart=` line,
/// the `ProgramArguments` array, or the `Arguments` element.
///
/// # Errors
/// As [`check_registrable_text`] states.
fn render_command(host: &AutostartHost) -> Result<String, String> {
    let arguments = build_router_arguments(host)?;
    Ok(match host.init_system {
        // With the `:`, systemd replaces no `$` in the command.
        InitSystem::Systemd => format!(
            "ExecStart=:{}",
            arguments
                .iter()
                .map(|argument| quote_systemd_word(argument))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        InitSystem::Launchd => format!(
            "<key>ProgramArguments</key>\n<array>\n{}</array>",
            arguments
                .iter()
                .map(|argument| format!("<string>{}</string>\n", escape_xml_text(argument)))
                .collect::<String>()
        ),
        // `conhost.exe --headless` runs the program with no window.
        InitSystem::TaskScheduler => format!(
            "<Arguments>--headless {}</Arguments>",
            escape_xml_text(
                &arguments
                    .iter()
                    .map(|argument| quote_windows_argument(argument))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        ),
        InitSystem::Unmanaged => arguments
            .iter()
            .map(|argument| format!("'{}'", argument.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" "),
    })
}

/// The whole registration file. `did_start_lingering` writes
/// [`LINGERING_MARK_LINE`] into a systemd unit.
///
/// # Errors
/// As [`check_registrable_text`] states.
fn render_registration(host: &AutostartHost, did_start_lingering: bool) -> Result<String, String> {
    let command = render_command(host)?;
    let mut variables = Vec::new();
    for (variable_name, variable_value) in &host.router_variables {
        let variable_value = check_registrable_text(host.init_system, variable_value)?;
        variables.push((variable_name.as_str(), variable_value));
    }
    Ok(match host.init_system {
        InitSystem::Systemd => {
            let mark = if did_start_lingering {
                format!("{LINGERING_MARK_LINE}\n")
            } else {
                String::new()
            };
            let environment: String = variables
                .iter()
                .map(|(variable_name, variable_value)| {
                    format!(
                        "Environment={}\n",
                        quote_systemd_word(&format!("{variable_name}={variable_value}"))
                    )
                })
                .collect();
            format!(
                "# Written by `koshi autostart on`. `koshi autostart off` removes it.\n\
                 [Unit]\nDescription=koshi router\n{mark}\n\
                 [Service]\n{command}\n{environment}\
                 KillMode=process\nOOMPolicy=continue\nRestart=on-failure\n\
                 RestartForceExitStatus=SIGHUP SIGINT SIGTERM SIGPIPE\n\n\
                 [Install]\nWantedBy=default.target\n"
            )
        }
        InitSystem::Launchd => {
            let environment: String = variables
                .iter()
                .map(|(variable_name, variable_value)| {
                    format!(
                        "<key>{variable_name}</key>\n<string>{}</string>\n",
                        escape_xml_text(variable_value)
                    )
                })
                .collect();
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                 \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                 <plist version=\"1.0\">\n<dict>\n\
                 <key>Label</key>\n<string>{LAUNCH_AGENT_LABEL}</string>\n\
                 {command}\n\
                 <key>EnvironmentVariables</key>\n<dict>\n{environment}</dict>\n\
                 <key>KeepAlive</key>\n<dict>\n<key>SuccessfulExit</key>\n<false/>\n</dict>\n\
                 <key>AbandonProcessGroup</key>\n<true/>\n\
                 <key>ProcessType</key>\n<string>Interactive</string>\n\
                 </dict>\n</plist>\n"
            )
        }
        InitSystem::TaskScheduler => {
            let account_name = escape_xml_text(&host.account_name);
            // Priority 4 is the normal priority class. The default, 7, is below
            // normal.
            format!(
                "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
                 <Triggers><LogonTrigger><UserId>{account_name}</UserId></LogonTrigger></Triggers>\n\
                 <Principals><Principal id=\"Author\"><UserId>{account_name}</UserId>\
                 <LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>\
                 </Principal></Principals>\n\
                 <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\
                 <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\
                 <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\
                 <ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>4</Priority></Settings>\n\
                 <Actions Context=\"Author\"><Exec><Command>%SystemRoot%\\System32\\conhost.exe</Command>{command}</Exec></Actions>\n\
                 </Task>\n"
            )
        }
        InitSystem::Unmanaged => command,
    })
}

/// The output of `program` when it ran and ended with code `0`.
///
/// # Errors
/// A sentence naming the command and what it wrote.
fn run_successfully(
    run_command: &mut RunCommand<'_>,
    program: &str,
    arguments: &[&str],
) -> Result<CommandOutput, String> {
    let command_output = run_command(program, arguments)
        .map_err(|run_error| format!("`{program}` could not be run: {run_error}"))?;
    if command_output.exit_code == Some(0) {
        return Ok(command_output);
    }
    Err(format!(
        "`{program} {}` failed: {}",
        arguments.join(" "),
        describe_failure(&command_output)
    ))
}

/// What a failed command wrote, or its exit code when it wrote nothing.
fn describe_failure(command_output: &CommandOutput) -> String {
    let written_text = match command_output.stderr.trim() {
        "" => command_output.stdout.trim(),
        error_text => error_text,
    };
    match written_text {
        "" => match command_output.exit_code {
            Some(exit_code) => format!("exit code {exit_code}"),
            None => "a signal ended it".to_string(),
        },
        written_text => sanitize_reported_text(written_text),
    }
}

/// The text of the registration file, or `None` when there is none.
fn load_registration_file(host: &AutostartHost) -> Result<Option<String>, String> {
    let Some(registration_path) = find_registration_file_path(host) else {
        return Ok(None);
    };
    match std::fs::read_to_string(&registration_path) {
        Ok(text) => Ok(Some(text)),
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(read_error) => Err(format!(
            "{} could not be read: {read_error}",
            registration_path.display()
        )),
    }
}

/// Write `registration_text` to the registration file of `host`, whole or not
/// at all.
fn write_registration_file(
    host: &AutostartHost,
    registration_text: &str,
) -> Result<PathBuf, String> {
    let registration_path =
        find_registration_file_path(host).ok_or("this system has no registration file")?;
    let write_file = || -> io::Result<()> {
        if let Some(parent_directory) = registration_path.parent() {
            std::fs::create_dir_all(parent_directory)?;
        }
        let written_path = registration_path.with_extension("new");
        std::fs::write(&written_path, registration_text)?;
        std::fs::rename(&written_path, &registration_path)
    };
    write_file().map_err(|write_error| {
        format!(
            "{} could not be written: {write_error}",
            registration_path.display()
        )
    })?;
    Ok(registration_path)
}

/// Delete the registration file of `host`. A file that is not there is deleted.
fn delete_registration_file(host: &AutostartHost) -> Result<(), String> {
    let Some(registration_path) = find_registration_file_path(host) else {
        return Ok(());
    };
    match std::fs::remove_file(&registration_path) {
        Err(delete_error) if delete_error.kind() != io::ErrorKind::NotFound => Err(format!(
            "{} could not be deleted: {delete_error}",
            registration_path.display()
        )),
        _ => Ok(()),
    }
}

/// Ask the system about the registration.
///
/// # Errors
/// A sentence saying why the system cannot be asked.
fn read_autostart_state(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
) -> Result<AutostartState, String> {
    match host.init_system {
        InitSystem::Systemd => read_systemd_state(host, run_command),
        InitSystem::Launchd => read_launchd_state(host, run_command),
        InitSystem::TaskScheduler => read_task_state(host, run_command),
        InitSystem::Unmanaged => Ok(AutostartState::Off),
    }
}

/// The value of the property `property_name` that systemd-logind holds for the
/// account of `host`.
fn read_login_property(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
    property_name: &str,
) -> Result<String, String> {
    let loginctl_output = run_successfully(
        run_command,
        "loginctl",
        &[
            "show-user",
            &host.user_id.to_string(),
            &format!("--property={property_name}"),
            "--value",
        ],
    )?;
    Ok(loginctl_output.stdout.trim().to_string())
}

/// Whether lingering is on for the account of `host`.
fn read_lingering(host: &AutostartHost, run_command: &mut RunCommand<'_>) -> Result<bool, String> {
    Ok(read_login_property(host, run_command, "Linger")? == "yes")
}

/// Whether the account of `host` has a login session, as sd_uid_get_state(3)
/// states it: `online` or `active`. An account that only lingers has none.
fn is_logged_in(host: &AutostartHost, run_command: &mut RunCommand<'_>) -> Result<bool, String> {
    let login_state = read_login_property(host, run_command, "State")?;
    Ok(matches!(login_state.as_str(), "online" | "active"))
}

/// [`read_autostart_state`] on systemd.
fn read_systemd_state(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
) -> Result<AutostartState, String> {
    let systemctl_output = run_successfully(
        run_command,
        "systemctl",
        &[
            "--user",
            "show",
            SYSTEMD_UNIT_NAME,
            "--property=LoadState,UnitFileState,ExecStart",
        ],
    )?;
    let property = |property_name: &str| {
        systemctl_output
            .stdout
            .lines()
            .find_map(|line| line.strip_prefix(property_name)?.strip_prefix('='))
            .unwrap_or_default()
    };
    let program_path = property("ExecStart")
        .strip_prefix("{ path=")
        .and_then(|rest| rest.split_once(" ; argv[]="))
        .map(|(path, _)| PathBuf::from(path));
    let partial = |problem: String| AutostartState::Partial {
        program_path: program_path.clone(),
        problem,
    };
    let is_enabled = property("UnitFileState") == "enabled";
    Ok(match property("LoadState") {
        "not-found" if load_registration_file(host)?.is_none() => AutostartState::Off,
        "loaded" if !is_enabled => partial(format!("{SYSTEMD_UNIT_NAME} is not enabled")),
        "loaded" => match program_path.clone() {
            Some(program_path) => AutostartState::On {
                program_path,
                starts_before_login: read_lingering(host, run_command)?,
            },
            None => partial(format!("{SYSTEMD_UNIT_NAME} names no program")),
        },
        load_state => partial(format!(
            "systemd has not loaded {SYSTEMD_UNIT_NAME} ({load_state})"
        )),
    })
}

/// [`read_autostart_state`] on macOS.
fn read_launchd_state(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
) -> Result<AutostartState, String> {
    let registration_path =
        find_registration_file_path(host).ok_or("this system has no registration file")?;
    if load_registration_file(host)?.is_none() {
        return Ok(AutostartState::Off);
    }
    let program_output = run_command(
        "plutil",
        &[
            "-extract",
            "ProgramArguments.0",
            "raw",
            "-o",
            "-",
            &registration_path.to_string_lossy(),
        ],
    )
    .map_err(|run_error| format!("`plutil` could not be run: {run_error}"))?;
    if program_output.exit_code != Some(0) {
        return Ok(AutostartState::Partial {
            program_path: None,
            problem: format!(
                "{} names no program that macOS can read",
                registration_path.display()
            ),
        });
    }
    let program_path = PathBuf::from(program_output.stdout.trim_end_matches('\n'));
    let disabled_output = run_successfully(
        run_command,
        "launchctl",
        &["print-disabled", &format!("gui/{}", host.user_id)],
    )?;
    let quoted_label = format!("\"{LAUNCH_AGENT_LABEL}\"");
    let is_disabled = disabled_output.stdout.lines().any(|line| {
        line.split_once("=>").is_some_and(|(label, value)| {
            label.trim() == quoted_label && matches!(value.trim(), "true" | "disabled")
        })
    });
    Ok(if is_disabled {
        AutostartState::Partial {
            program_path: Some(program_path),
            problem: "macOS has the item turned off".to_string(),
        }
    } else {
        AutostartState::On {
            program_path,
            starts_before_login: false,
        }
    })
}

/// The name of the task of the account of `host`.
fn build_task_name(host: &AutostartHost) -> String {
    format!("koshi-router-{}", host.account_name.replace('\\', "-"))
}

/// `text` as a PowerShell expression that needs no quoting.
fn build_script_text(text: &str) -> String {
    format!(
        "[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))",
        base64::engine::general_purpose::STANDARD.encode(text)
    )
}

/// `script` as the value of `powershell -EncodedCommand`: base64 of its
/// UTF-16.
fn encode_powershell_script(script: &str) -> String {
    let utf16_bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16_bytes)
}

/// The script that runs `operation` against the root folder `$folder` of the
/// Task Scheduler, with the task name in `$name`. It exits with
/// [`TASK_MISSING_EXIT_CODE`] for a task that is not there and
/// [`TASK_DENIED_EXIT_CODE`] for a refusal of the caller's rights.
fn build_task_script(host: &AutostartHost, operation: &str) -> String {
    format!(
        "$ErrorActionPreference='Stop'\n\
         $ProgressPreference='SilentlyContinue'\n\
         [Console]::OutputEncoding=[Text.Encoding]::UTF8\n\
         try {{\n\
         $scheduler=New-Object -ComObject Schedule.Service\n\
         $scheduler.Connect()\n\
         $folder=$scheduler.GetFolder('\\')\n\
         $name={}\n\
         {operation}\n\
         }} catch {{\n\
         $failure=$_.Exception.GetBaseException()\n\
         [Console]::Error.WriteLine($failure.Message)\n\
         if($failure.HResult -eq -2147024894){{exit {TASK_MISSING_EXIT_CODE}}}\n\
         if($failure.HResult -eq -2147024891){{exit {TASK_DENIED_EXIT_CODE}}}\n\
         exit 1\n\
         }}\n",
        build_script_text(&build_task_name(host))
    )
}

/// Run `script` in PowerShell.
fn run_powershell(run_command: &mut RunCommand<'_>, script: &str) -> Result<CommandOutput, String> {
    run_command(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encode_powershell_script(script),
        ],
    )
    .map_err(|run_error| format!("`powershell` could not be run: {run_error}"))
}

/// Run `operation` on the task of `host`. A task that is not there passes. When
/// the system refuses the caller's rights, say so through `report` and run it
/// once as an administrator, which Windows asks the person for.
fn change_task(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
    operation: &str,
    report: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let script = build_task_script(host, operation);
    let powershell_output = run_powershell(run_command, &script)?;
    match powershell_output.exit_code {
        Some(0 | TASK_MISSING_EXIT_CODE) => Ok(()),
        Some(TASK_DENIED_EXIT_CODE) => {
            report(&format!(
                "Windows refused this without an administrator: {}\nkoshi asks for the \
                 administrator now.",
                describe_failure(&powershell_output)
            ));
            let elevated_script = format!(
                "$ErrorActionPreference='Stop'\n\
                 $ProgressPreference='SilentlyContinue'\n\
                 $program=Join-Path ([Environment]::SystemDirectory) \
                 'WindowsPowerShell\\v1.0\\powershell.exe'\n\
                 $process=Start-Process $program -Verb RunAs -Wait -PassThru -WindowStyle \
                 Hidden -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{}'\n\
                 exit $process.ExitCode\n",
                encode_powershell_script(&script)
            );
            let elevated_output = run_powershell(run_command, &elevated_script)?;
            match elevated_output.exit_code {
                Some(0 | TASK_MISSING_EXIT_CODE) => Ok(()),
                _ => Err(format!(
                    "the task was not changed as an administrator: {}",
                    describe_failure(&elevated_output)
                )),
            }
        }
        _ => Err(format!(
            "the Task Scheduler refused: {}",
            describe_failure(&powershell_output)
        )),
    }
}

/// [`read_autostart_state`] on Windows.
fn read_task_state(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
) -> Result<AutostartState, String> {
    let script = build_task_script(host, "[Console]::Out.Write($folder.GetTask($name).Xml)");
    let powershell_output = run_powershell(run_command, &script)?;
    match powershell_output.exit_code {
        Some(0) => {}
        Some(TASK_MISSING_EXIT_CODE) if load_registration_file(host)?.is_none() => {
            return Ok(AutostartState::Off);
        }
        Some(TASK_MISSING_EXIT_CODE) => {
            return Ok(AutostartState::Partial {
                program_path: None,
                problem: "the Task Scheduler has no task for koshi".to_string(),
            });
        }
        _ => {
            return Err(format!(
                "the Task Scheduler could not be asked: {}",
                describe_failure(&powershell_output)
            ))
        }
    }
    let element_text = |element_name: &str| {
        let (_, rest) = powershell_output
            .stdout
            .split_once(&format!("<{element_name}>"))?;
        let (text, _) = rest.split_once(&format!("</{element_name}>"))?;
        Some(
            text.replace("&quot;", "\"")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&"),
        )
    };
    let program_path = element_text("Arguments")
        .as_deref()
        .and_then(|arguments| arguments.strip_prefix("--headless \""))
        .and_then(|rest| rest.split_once('"'))
        .map(|(path, _)| PathBuf::from(path));
    let is_disabled = element_text("Settings")
        .is_some_and(|settings| settings.contains("<Enabled>false</Enabled>"));
    let partial = |problem: &str| AutostartState::Partial {
        program_path: program_path.clone(),
        problem: problem.to_string(),
    };
    Ok(match program_path.clone() {
        _ if is_disabled => partial("the task is disabled"),
        _ if load_registration_file(host)?.is_none() => {
            partial("the file that the task reads is gone")
        }
        Some(program_path) => AutostartState::On {
            program_path,
            starts_before_login: false,
        },
        None => partial("the task names no koshi program"),
    })
}

/// The first line of the question of `on`, and what turning it on does.
fn render_question(host: &AutostartHost) -> String {
    let program = host.program_path.display();
    match host.init_system {
        InitSystem::Systemd => format!(
            "`koshi autostart on` registers the user unit {SYSTEMD_UNIT_NAME} for {program}.\n\
             koshi then starts with this machine, before anyone logs in. It turns on lingering \
             for your account, which also starts your other user units with the machine."
        ),
        InitSystem::Launchd => format!(
            "`koshi autostart on` adds a LaunchAgent to ~/Library/LaunchAgents for {program}.\n\
             koshi then starts when you log in."
        ),
        InitSystem::TaskScheduler | InitSystem::Unmanaged => format!(
            "`koshi autostart on` adds a task to the Task Scheduler for {program}.\n\
             koshi then starts when you log in."
        ),
    }
}

/// What `status` and `on` say on a system that koshi registers nothing with.
fn render_unmanaged(host: &AutostartHost) -> Result<String, String> {
    Ok(format!(
        "This machine does not run systemd, so koshi registers nothing. To start koshi with the \
         machine, have your init system run this command as your account, and run it again when \
         it fails:\n  {}",
        render_command(host)?
    ))
}

/// `koshi autostart on`. `ask` asks one question and gives `None` with no
/// terminal; `is_confirmed` answers yes with no question. `report` prints one
/// message.
///
/// A registration that the system already starts, with this command, changes
/// nothing.
///
/// # Errors
/// A sentence saying what was not done and what stays registered.
fn turn_on(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
    is_confirmed: bool,
    ask: impl FnOnce(&str) -> Option<bool>,
    is_remote_access_enabled: bool,
    report: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if host.init_system == InitSystem::Unmanaged {
        return Err(render_unmanaged(host)?);
    }
    let command = render_command(host)?;
    let registered_text = load_registration_file(host)?;
    let is_same_command = registered_text
        .as_deref()
        .is_some_and(|text| text.contains(&command));
    let starts_before_login = host.init_system == InitSystem::Systemd;
    let autostart_state = read_autostart_state(host, run_command)?;
    let is_registered = is_same_command
        && autostart_state
            == AutostartState::On {
                program_path: host.program_path.clone(),
                starts_before_login,
            };
    let when_text = if starts_before_login {
        "with this machine"
    } else {
        "when you log in"
    };
    let report_notes = |report: &mut dyn FnMut(&str)| {
        if !starts_before_login {
            report(LOGIN_NOTE);
        }
        if !is_remote_access_enabled {
            report(REMOTE_OFF_NOTE);
        }
    };
    if is_registered {
        report(&format!(
            "koshi already starts {when_text}. Nothing changed."
        ));
        report_notes(report);
        return Ok(());
    }
    // A path that no registration can hold is refused before the question.
    render_registration(host, false)?;
    let question = render_question(host);
    if is_confirmed {
        report(&question);
    } else {
        match ask(&format!("{question}\nTurn it on? [Y/n] ")) {
            Some(true) => {}
            Some(false) => {
                report("koshi changed nothing.");
                return Ok(());
            }
            None => {
                return Err(format!(
                    "{question}\nkoshi changed nothing: there is no terminal to ask in. Run \
                     `koshi autostart on --yes` to turn it on"
                ))
            }
        }
    }
    match host.init_system {
        InitSystem::Systemd => register_systemd_unit(host, run_command)?,
        InitSystem::Launchd => {
            let was_loaded = register_launch_agent(host, run_command)?;
            if was_loaded && registered_text.is_some() && !is_same_command {
                report("The new program starts at your next login.");
            }
        }
        InitSystem::TaskScheduler => register_task(host, run_command, report)?,
        InitSystem::Unmanaged => {}
    }
    match read_autostart_state(host, run_command)? {
        AutostartState::On { .. } => {}
        autostart_state => return Err(render_status(host, &autostart_state)),
    }
    report(&if starts_before_login {
        "koshi now starts with this machine, before anyone logs in.".to_string()
    } else {
        "koshi now starts when you log in.".to_string()
    });
    report_notes(report);
    Ok(())
}

/// Write the unit, enable it, turn lingering on, and start it.
fn register_systemd_unit(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
) -> Result<(), String> {
    let was_marked = load_registration_file(host)?
        .is_some_and(|text| text.lines().any(|line| line == LINGERING_MARK_LINE));
    let was_lingering = read_lingering(host, run_command)?;
    let unit_path = write_registration_file(
        host,
        &render_registration(host, was_marked || !was_lingering)?,
    )?;
    let written =
        |step_error: String| format!("{step_error}. {} stays written", unit_path.display());
    for arguments in [
        &["--user", "daemon-reload"][..],
        &["--user", "enable", SYSTEMD_UNIT_NAME][..],
    ] {
        run_successfully(run_command, "systemctl", arguments).map_err(written)?;
    }
    if !was_lingering {
        if let Err(linger_error) = run_successfully(run_command, "loginctl", &["enable-linger"]) {
            // Lingering is not on, so the unit does not say that koshi did it.
            write_registration_file(host, &render_registration(host, was_marked)?)?;
            return Err(format!(
                "koshi starts when you log in, and not before: {linger_error}"
            ));
        }
    }
    // A unit that failed too often starts again only after this.
    let _ = run_command("systemctl", &["--user", "reset-failed", SYSTEMD_UNIT_NAME]);
    run_successfully(
        run_command,
        "systemctl",
        &["--user", "start", "--no-block", SYSTEMD_UNIT_NAME],
    )
    .map_err(written)?;
    Ok(())
}

/// Write the LaunchAgent and have launchd start it. A job that launchd already
/// holds is not removed, so no running router stops. `true` for such a job,
/// which keeps the definition it was loaded with.
fn register_launch_agent(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
) -> Result<bool, String> {
    let job_target = format!("gui/{}/{LAUNCH_AGENT_LABEL}", host.user_id);
    let was_loaded = run_command("launchctl", &["print", &job_target])
        .is_ok_and(|launchctl_output| launchctl_output.exit_code == Some(0));
    let plist_path = write_registration_file(host, &render_registration(host, false)?)?;
    let domain_target = format!("gui/{}", host.user_id);
    let _ = run_command("launchctl", &["enable", &job_target]);
    if was_loaded {
        let _ = run_command("launchctl", &["kickstart", &job_target]);
        return Ok(true);
    }
    run_successfully(
        run_command,
        "launchctl",
        &["bootstrap", &domain_target, &plist_path.to_string_lossy()],
    )
    .map_err(|load_error| {
        format!(
            "{load_error}. {} stays written, and koshi starts at your next login",
            plist_path.display()
        )
    })?;
    Ok(false)
}

/// Write the task file, register the task, and run it, in one script. The
/// script holds the XML itself, so a script that runs as an administrator reads
/// no file of the account.
fn register_task(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
    report: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let task_xml = render_registration(host, false)?;
    write_registration_file(host, &task_xml)?;
    // A here-string ends only at a line that starts with `'@`, and every line
    // of the XML starts with `<`. 6 is create or update, and 3 is the
    // interactive token of the account. A task that does not run now starts at
    // the next login.
    let register_operation = format!(
        "$xml=@'\n{task_xml}'@\n\
         $null=$folder.RegisterTask($name,$xml,6,$null,$null,3)\n\
         try {{ $null=$folder.GetTask($name).Run($null) }} catch {{ }}"
    );
    change_task(host, run_command, &register_operation, report)
}

/// `koshi autostart off`. Stops no router and no session.
///
/// # Errors
/// A sentence saying what is still registered.
fn turn_off(
    host: &AutostartHost,
    run_command: &mut RunCommand<'_>,
    report: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if host.init_system == InitSystem::Unmanaged {
        report(
            "koshi registered nothing on this machine. If your init system runs koshi, remove the \
             command there.",
        );
        return Ok(());
    }
    let registered_text = load_registration_file(host)?;
    if registered_text.is_none() && read_autostart_state(host, run_command)? == AutostartState::Off
    {
        report("koshi is not registered to start with this machine. Nothing changed.");
        return Ok(());
    }
    let did_start_lingering =
        registered_text.is_some_and(|text| text.lines().any(|line| line == LINGERING_MARK_LINE));
    // With no login, the end of lingering ends the sessions that run.
    let should_end_lingering = did_start_lingering && is_logged_in(host, run_command)?;
    match host.init_system {
        InitSystem::Systemd => {
            // With no unit file left, `disable` fails and nothing is enabled.
            let _ = run_command("systemctl", &["--user", "disable", SYSTEMD_UNIT_NAME]);
            // The unit file holds the mark, and is read before it is deleted.
            if should_end_lingering {
                run_successfully(run_command, "loginctl", &["disable-linger"])?;
            }
            delete_registration_file(host)?;
            run_successfully(run_command, "systemctl", &["--user", "daemon-reload"])?;
        }
        InitSystem::Launchd => delete_registration_file(host)?,
        InitSystem::TaskScheduler => {
            change_task(host, run_command, "$folder.DeleteTask($name,0)", report)?;
            delete_registration_file(host)?;
        }
        InitSystem::Unmanaged => {}
    }
    match read_autostart_state(host, run_command)? {
        AutostartState::Off => {}
        state => return Err(render_status(host, &state)),
    }
    report("koshi no longer starts with this machine. Running sessions keep running.");
    if should_end_lingering {
        report(
            "Lingering is off again: a router that started with this machine ends when you log \
             out, and its sessions end with it.",
        );
    } else if did_start_lingering {
        report(
            "Lingering stays on for your account: you are not logged in on this machine, and \
             turning it off now ends the running sessions. `loginctl disable-linger` turns it off.",
        );
    } else if host.init_system == InitSystem::Systemd && read_lingering(host, run_command)? {
        report(
            "Lingering stays on for your account: koshi did not turn it on. `loginctl \
             disable-linger` turns it off.",
        );
    }
    Ok(())
}

/// What `koshi autostart status` prints for `autostart_state`.
fn render_status(host: &AutostartHost, autostart_state: &AutostartState) -> String {
    if host.init_system == InitSystem::Unmanaged {
        return render_unmanaged(host).unwrap_or_else(|refusal| refusal);
    }
    let program_line = |program_path: &Path| {
        format!(
            "program: {}",
            sanitize_reported_text(&program_path.to_string_lossy())
        )
    };
    match autostart_state {
        AutostartState::Off => "koshi does not start with this machine. Run `koshi autostart on` \
                                to turn it on."
            .to_string(),
        AutostartState::On {
            program_path,
            starts_before_login: true,
        } => format!(
            "koshi starts with this machine, before anyone logs in.\n{}",
            program_line(program_path)
        ),
        AutostartState::On { program_path, .. } if host.init_system == InitSystem::Systemd => {
            format!(
                "koshi starts when you log in, and not before: lingering is off for your \
                 account.\n{}\nRun `koshi autostart on` to turn it on.",
                program_line(program_path)
            )
        }
        AutostartState::On { program_path, .. } => format!(
            "koshi starts when you log in.\n{}\n{LOGIN_NOTE}",
            program_line(program_path)
        ),
        AutostartState::Partial {
            program_path,
            problem,
        } => {
            let program_line = program_path
                .as_deref()
                .map(|program_path| format!("{}\n", program_line(program_path)))
                .unwrap_or_default();
            format!(
                "koshi is registered in part: {problem}.\n{program_line}Run `koshi autostart on` \
                 to finish, or `koshi autostart off` to remove it."
            )
        }
    }
}
