//! The `koshi` binary entrypoint.

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use clap::Parser;
use koshi::autostart;
use koshi::cli::{
    self, parse_session_reference, ActionsCommand, Cli, CliCommand, DebugCommand, InspectTarget,
    KeysCommand, OutputFormat,
};
use koshi::config_command;
use koshi::doctor;
use koshi::file_transfer;
use koshi::folder_cmd;
use koshi::forward_cmd;
use koshi::invite;
use koshi::join;
use koshi::keymap::{self, KeymapView};
use koshi::output;
use koshi::remote_cmd;
use koshi::session_control;
use koshi::targeting::{self, Route};
use koshi::updater;
use koshi::version;
use koshi_client::attach;
use koshi_config::conflict::KeymapVerdict;
use koshi_config::layer::PartialKoshiConfig;
use koshi_core::command::{CliExitCode, Command, CommandResult, DetachArgs};
use koshi_core::command_target::{DetachTarget, SessionRequest, TabReference};
use koshi_core::notification::end_sentence;
use koshi_daemon::login_environment;
use koshi_daemon::pty_supervisor;
use koshi_daemon::router;
use koshi_daemon::session_server::{self, ResumeSupport};
use koshi_ipc::remote_state::is_remote_access_enabled;
use koshi_link::config;
use koshi_link::discovery::{self, SessionRow};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client;
use koshi_link::remote_client;
use koshi_link::router_client;
use koshi_link::server_versions::build_unreachable_server_error;
use koshi_link::targeting::resolve_tab_reference;

const CLI_PARSER_STACK_SIZE_BYTES: usize = 2 * 1024 * 1024;

fn main() -> ExitCode {
    // `SIGCHLD` takes its default action in this process, whatever action the
    // process that started it left: each child this process starts stays
    // waitable until a wait collects it.
    #[cfg(unix)]
    // SAFETY: `signal` with `SIG_DFL` installs no handler.
    let _ = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };

    // On Windows, the standard handles of this process pass to no child
    // process by inheritance.
    #[cfg(windows)]
    koshi_host::standard_handles::clear_standard_handle_inheritance();

    // A program file named after a viewer or clipboard tool, such as `xclip`,
    // runs as that tool's stand-in and reads no koshi command line.
    #[cfg(unix)]
    if let Some(viewer_tool_name) = koshi::viewer_tool::find_invoked_viewer_tool() {
        return koshi::viewer_tool::run_viewer_tool(viewer_tool_name);
    }

    // Usage errors print through clap and exit 2; --help/--version exit 0.
    let cli = parse_cli_arguments();

    // A failure prints `koshi: <error>` on standard error before the process
    // exits with that error's code. The router, a session server, and the
    // process holding a session's panes first write their failure to their
    // own log at error level.
    let cli_exit_code = match run_cli_invocation(&cli) {
        Ok(()) => CliExitCode::Success,
        Err(cli_error) => {
            eprintln!("koshi: {}", end_sentence(&cli_error.to_string()));
            CliExitCode::from(&cli_error)
        }
    };

    koshi_host::process_end::end_process(cli_exit_code.get_exit_code())
}

/// Parse command-line arguments on a dedicated stack and return the typed CLI.
/// Exit with code 1 when the parser thread cannot start or complete.
fn parse_cli_arguments() -> Cli {
    let parser_thread = match std::thread::Builder::new()
        .name("koshi-cli-parser".to_string())
        .stack_size(CLI_PARSER_STACK_SIZE_BYTES)
        .spawn(Cli::parse)
    {
        Ok(parser_thread) => parser_thread,
        Err(spawn_error) => {
            eprintln!("koshi: failed to start CLI parser: {spawn_error}.");
            std::process::exit(CliExitCode::RuntimeAction.get_exit_code());
        }
    };

    match parser_thread.join() {
        Ok(cli) => cli,
        Err(_) => {
            eprintln!("koshi: CLI parser thread failed.");
            std::process::exit(CliExitCode::RuntimeAction.get_exit_code());
        }
    }
}

/// Run one parsed invocation, reporting failures as a [`CliError`]. The
/// `actions` query, the read-only `keys` queries and the `doctor` checks
/// render locally; the discovery queries render what the running sessions
/// report about themselves; the headless launch creates a session and prints
/// its id; the bare launch creates a session and attaches this terminal to
/// it; the action verbs travel a session's control socket as commands. Inside
/// a pane they go to the pane's own
/// session; outside one, the routing layer picks the target session from the
/// explicit `--session`/`--tab`/`--pane`/`--client` flags, else defaults to
/// the only running session. `--remote` names another machine and picks the
/// target from that machine's sessions instead, by the same rules.
fn run_cli_invocation(cli: &Cli) -> Result<(), CliError> {
    // Read by the router from a login shell: nothing else runs first.
    if let Some(CliCommand::PrintEnvironment) = &cli.command {
        return login_environment::write_environment(&mut io::stdout().lock(), std::env::vars_os())
            .map_err(|write_error| CliError::Runtime {
                detail: format!("the environment could not be written: {write_error}"),
            });
    }

    // `koshi.kdl` is read here once for every command. A service command
    // migrates the config files first, and its `koshi.kdl` and the profile a
    // seeded session opens come from the text that migration read or wrote. A
    // service command whose config migration fails prints the failure on
    // stderr and starts anyway. A router and a session server also write it to
    // their logs. The next service start runs the migration again.
    // `koshi config migrate` keeps the parse of the `koshi.kdl` read here for
    // its migration.
    let config_directory = koshi_paths::resolve_config_directory();
    let config_command::StartupConfig {
        loaded_app_config,
        config_migration_error,
        loaded_profile,
        app_config_file_for_migration,
    } = config_command::load_config_for_command(cli.command.as_ref(), config_directory.as_deref());
    if let Some(config_migration_error) = &config_migration_error {
        eprintln!(
            "koshi: {} koshi starts with the config files as they are.",
            end_sentence(&config_migration_error.to_string())
        );
    }

    // `apply_beta_gate` sets the process-wide flag every `#[beta_feature]`
    // entry point reads, before any verb dispatches. One
    // `allow-beta-features` answer covers the CLI verbs and the interactive
    // launch alike. A router, a session server, or a client this process
    // becomes starts on the same `koshi.kdl`.
    config::apply_beta_gate(loaded_app_config.find_app_config_layer().cloned());

    // `--remote` runs with every command [`CliCommand::can_run_on_server`]
    // accepts, and with no command, which starts a session on that machine.
    // Every other verb is refused.
    if cli.remote_server_reference.is_some()
        && !cli
            .command
            .as_ref()
            .is_none_or(CliCommand::can_run_on_server)
    {
        let detail = if matches!(cli.command, Some(CliCommand::Doctor { .. })) {
            "`koshi doctor` checks the machine it runs on. To check another machine, run it there"
        } else {
            "--remote works with `join`, the `list-*` commands, `inspect`, `detach`, \
             `kill-session`, `server-version`, `download`, `upload`, `forward`, the action \
             verbs, and alone to start a session, such as `koshi --remote <server>`"
        };
        return Err(CliError::InvalidArgs {
            detail: detail.to_string(),
        });
    }

    // `--remote` names a session by its id or name: `<user id>/<session id>`
    // is refused with it, and so is any other text with a `/`.
    if cli.remote_server_reference.is_some() {
        let owned_session_id = cli
            .command
            .as_ref()
            .map(CliCommand::find_owned_session_argument)
            .transpose()
            .map_err(|detail| CliError::InvalidArgs { detail })?
            .flatten();
        if let Some(owned_session_id) = owned_session_id {
            return Err(CliError::InvalidArgs {
                detail: format!(
                    "--remote takes a session id or name, not `{owned_session_id}`, \
                     which names a folder of this machine's shared directory"
                ),
            });
        }
    }

    // Only the server decides which accounts of it reach a session.
    if cli.remote_server_reference.is_some() && cli.should_allow_other_users {
        return Err(CliError::InvalidArgs {
            detail: "--allow-other-users does not work with --remote: only the other machine \
                     decides which of its accounts reach a session"
                .to_string(),
        });
    }

    // `--allow-other-users` is refused on Windows, where only the user who
    // started a session reaches it.
    if cfg!(windows) && cli.should_allow_other_users {
        return Err(CliError::InvalidArgs {
            detail: "--allow-other-users works on macOS and Linux only. On Windows only you reach your sessions"
                .to_string(),
        });
    }

    if let Some(CliCommand::Actions { command }) = &cli.command {
        // `actions list` and `actions explain` render from the static action
        // table on this machine and ask nothing over IPC. `actions run` is an
        // action verb and travels a session's control socket below.
        if let Some(actions_query_result) = run_actions_query(command) {
            return actions_query_result;
        }
    }

    if let Some(CliCommand::Keys { command }) = &cli.command {
        // Every keys verb is a read-only query folding the user's keybinding
        // file onto the built-in defaults locally.
        return run_keys_query(command);
    }

    if let Some(CliCommand::Config { command }) = &cli.command {
        return config_command::run_config_command(
            command,
            &loaded_app_config.app_config_outcome,
            app_config_file_for_migration,
        );
    }

    if let Some(CliCommand::Autostart { command }) = &cli.command {
        return autostart::run_autostart_command(command, InSessionContext::from_env()?.as_ref());
    }

    if let Some(CliCommand::Invite {
        invited_identity,
        session_reference,
        grant_expiry,
        tailscale_device_word,
        should_draw_qr,
        should_cancel,
        should_list,
        revoked_identity,
        output_format,
    }) = &cli.command
    {
        // Every run asks the router, which owns the token store, over this
        // machine's own socket.
        let in_session_context = InSessionContext::from_env()?;
        if *should_cancel {
            return invite::run_cancel_invites(in_session_context.as_ref());
        }
        if *should_list {
            return invite::run_list_grants(
                session_reference.as_ref(),
                *output_format,
                in_session_context.as_ref(),
            );
        }
        if let Some(revoked_identity) = revoked_identity {
            return invite::run_revoke_grants(
                revoked_identity,
                session_reference.as_ref(),
                in_session_context.as_ref(),
            );
        }
        if let Some(tailscale_device_word) = tailscale_device_word {
            return invite::run_create_tailscale_invite(
                tailscale_device_word,
                invited_identity.as_deref(),
                session_reference.as_ref(),
                *grant_expiry,
                in_session_context.as_ref(),
                config_directory.as_deref(),
            );
        }
        return invite::run_create_invite(
            invited_identity.as_deref(),
            session_reference.as_ref(),
            *grant_expiry,
            *should_draw_qr,
            in_session_context.as_ref(),
            config_directory.as_deref(),
        );
    }

    if let Some(CliCommand::Join {
        session_argument,
        should_use_invite,
    }) = &cli.command
    {
        // A code saves a server on this machine and connects to it. A pane
        // identity on this machine is not read.
        if let Some(session_argument) = session_argument {
            join::refuse_code_on_command_line(session_argument, *should_use_invite)?;
        }
        if *should_use_invite {
            return join::run_join_with_invite(
                cli.remote_server_reference.as_deref(),
                loaded_app_config,
            );
        }
    }

    if let Some(CliCommand::Attach { previous_arguments }) = &cli.command {
        let server_reference = cli.remote_server_reference.as_deref();
        let session_argument =
            join::parse_previous_attach_arguments(previous_arguments, server_reference)?;
        return match server_reference {
            Some(server_reference) => join::run_join_with_remote(
                server_reference,
                session_argument.as_deref(),
                loaded_app_config,
            ),
            None => attach::attach_selected_session(session_argument.as_deref(), loaded_app_config),
        };
    }

    if let Some(CliCommand::Remote { command }) = &cli.command {
        // Every remote verb reads or writes the saved-server store on this
        // machine and asks no running koshi. `edit` dials the server once.
        return remote_cmd::run_remote_command(command);
    }

    if let Some(CliCommand::Forward {
        local_specs,
        remote_specs,
        session_reference,
        command,
    }) = &cli.command
    {
        return forward_cmd::run_forward_command(
            local_specs,
            remote_specs,
            cli.remote_server_reference.as_deref(),
            session_reference.as_ref(),
            command.as_ref(),
        );
    }

    if let Some(CliCommand::Folder {
        server_reference,
        should_close,
        keep_directory,
    }) = &cli.command
    {
        return match keep_directory {
            Some(keep_directory) => {
                folder_cmd::run_keep_copies_command(server_reference, keep_directory)
            }
            None => folder_cmd::run_folder_command(server_reference, *should_close),
        };
    }

    if let Some(CliCommand::Open { targets, client_id }) = &cli.command {
        return koshi::viewer_open::run_open_command(targets, *client_id);
    }

    if let Some(CliCommand::Paste) = &cli.command {
        return koshi::paste::run_paste_command();
    }

    if let Some(CliCommand::Download {
        paths,
        client_id,
        destination_directory,
        should_replace,
    }) = &cli.command
    {
        // A download in a pane offers this machine's files to a terminal of
        // the pane's session. A download with `--remote` copies the server's
        // files to this machine over a new connection.
        return match cli.remote_server_reference.as_deref() {
            Some(server_reference) => file_transfer::run_remote_download(
                server_reference,
                paths,
                destination_directory.as_deref(),
                *should_replace,
                loaded_app_config.find_app_config_layer(),
            ),
            None => file_transfer::run_pane_download(
                InSessionContext::from_env()?.as_ref(),
                paths,
                *client_id,
            ),
        };
    }

    if let Some(CliCommand::Upload { local_paths }) = &cli.command {
        let Some(server_reference) = cli.remote_server_reference.as_deref() else {
            return Err(CliError::InvalidArgs {
                detail: "`koshi upload` needs `--remote`. To send a file into a pane, drop it on the window"
                    .to_string(),
            });
        };
        return file_transfer::run_remote_upload(
            server_reference,
            local_paths,
            loaded_app_config.find_app_config_layer(),
        );
    }

    if let Some(CliCommand::Doctor { output_format }) = &cli.command {
        // Doctor reads this machine's own files and asks the running router
        // one question. It dispatches no command and starts no router.
        return doctor::run_doctor_checks(*output_format, loaded_app_config);
    }

    if let Some(CliCommand::StartRouter { runtime_directory }) = &cli.command {
        // A session server runs this when its router ended. The router outlives
        // this process, and is no child of the session server.
        return router_client::start_router(runtime_directory).map(|_| ());
    }

    if let Some(CliCommand::ServeRouter {
        runtime_directory,
        should_wait_for_lock,
        is_autostarted,
        registration_file,
        original_soft_open_file_limit,
    }) = &cli.command
    {
        // This process becomes the router: it serves the control socket in
        // that directory until no session is left.
        let runtime_directory = match runtime_directory {
            Some(runtime_directory_path) => runtime_directory_path.clone(),
            None => ipc_client::resolve_runtime_directory()?,
        };
        let app_config_layer = loaded_app_config.into_app_config_layer();
        let serve_router = || {
            router::run_router(
                &runtime_directory,
                config_directory.as_deref(),
                app_config_layer.clone(),
                *should_wait_for_lock,
                config_migration_error.as_ref(),
                *original_soft_open_file_limit,
            )
            .map_err(|runtime_error| {
                tracing::error!(%runtime_error, "the router ends");
                runtime_error.to_string()
            })
        };
        let router_outcome = if *is_autostarted {
            autostart::run_autostarted_program(
                &runtime_directory,
                registration_file.as_deref(),
                app_config_layer.as_ref(),
                serve_router,
            )
        } else {
            serve_router()
        };
        return router_outcome.map_err(|detail| CliError::Runtime { detail });
    }

    if let Some(CliCommand::ServeSession {
        session_id,
        session_name,
        runtime_directory,
        profile_name: _,
        should_allow_other_users,
        resume_state_path,
        supervisor_token,
        supervisor_pid,
        should_read_start_details,
    }) = &cli.command
    {
        let start_details = should_read_start_details
            .then(session_server::read_start_details)
            .transpose()
            .map_err(|read_error| CliError::Runtime {
                detail: format!("the start details could not be read: {read_error}"),
            })?;
        // This process becomes one session's server: the router started it
        // and gave it the identity to seed the session under, or the image it
        // replaces started it and gave it the state to come up from.
        let runtime_directory = match runtime_directory {
            Some(runtime_directory_path) => runtime_directory_path.clone(),
            None => ipc_client::resolve_runtime_directory()?,
        };
        return session_server::run_session_server(
            &runtime_directory,
            config_directory.as_deref(),
            loaded_app_config,
            *session_id,
            session_name.clone(),
            loaded_profile,
            should_allow_other_users.then_some(true),
            resume_state_path.as_deref(),
            supervisor_token.as_ref(),
            *supervisor_pid,
            config_migration_error.as_ref(),
            start_details,
        )
        .map_err(|runtime_error| {
            tracing::error!(%runtime_error, "the session server ends");
            CliError::Runtime {
                detail: runtime_error.to_string(),
            }
        });
    }

    if let Some(CliCommand::ResumeSupport) = &cli.command {
        // A session server about to replace its own image runs the newly
        // installed binary this way, and reads this line to learn whether that
        // binary can take its carried state back. The line carries each bound
        // under two keys: `minimum_resume_format` and `min`,
        // `maximum_resume_format` and `max`.
        let resume_support = ResumeSupport::from_current_build();
        println!(
            "{}",
            serde_json::json!({
                "minimum_resume_format": resume_support.minimum_resume_format,
                "maximum_resume_format": resume_support.maximum_resume_format,
                "min": resume_support.minimum_resume_format,
                "max": resume_support.maximum_resume_format,
            })
        );
        return Ok(());
    }

    if let Some(CliCommand::ServePtySupervisor {
        session_id,
        supervisor_token,
        runtime_directory,
    }) = &cli.command
    {
        // This process becomes the holder of one session's panes: the session
        // server started it and gave it the session to serve and the secret a
        // link presents.
        let runtime_directory = match runtime_directory {
            Some(runtime_directory_path) => runtime_directory_path.clone(),
            None => ipc_client::resolve_runtime_directory()?,
        };
        return pty_supervisor::run_pty_supervisor(
            &runtime_directory,
            loaded_app_config.find_app_config_layer(),
            *session_id,
            supervisor_token.clone(),
        )
        .map_err(|runtime_error| {
            tracing::error!(%runtime_error, "the process holding the panes ends");
            CliError::Runtime {
                detail: runtime_error.to_string(),
            }
        });
    }

    if let Some(CliCommand::Update) = &cli.command {
        // `update` dispatches here, before any session is looked up.
        return updater::run_update_command(&loaded_app_config.app_config_outcome);
    }

    if let Some(CliCommand::RestartServers) = &cli.command {
        return updater::run_restart_servers_command();
    }

    if let Some(CliCommand::Version { output_format }) = &cli.command {
        // This program's own build. Nothing is asked over a socket.
        print!(
            "{}",
            output::render_client_version(
                &version::ClientVersion::build_client_version(),
                *output_format,
            )
        );
        return Ok(());
    }

    if let Some(CliCommand::ServerVersion {
        session_reference,
        output_format,
    }) = &cli.command
    {
        // Each koshi server names its own build in its greeting; this
        // dispatches no command. The rows print whether or not every server
        // answered, and the exit code carries the gap.
        let server_version_report = match cli.remote_server_reference.as_deref() {
            Some(server_reference) => targeting::list_remote_server_versions(
                server_reference,
                session_reference.as_ref(),
            )?,
            None => session_control::list_server_versions(
                session_reference.as_ref(),
                config::resolve_shared_sessions_base_directory_for_layer(
                    loaded_app_config.find_app_config_layer(),
                )
                .as_deref(),
            )?,
        };
        print!(
            "{}",
            output::render_server_versions(
                &server_version_report.server_version_rows,
                *output_format
            )
        );
        return match build_unreachable_server_error(
            &server_version_report.server_version_rows,
            server_version_report.unlisted_session_count,
            server_version_report.unread_path_count,
        ) {
            Some(unreachable_server_error) => Err(unreachable_server_error),
            None => Ok(()),
        };
    }

    if let Some(command) = cli
        .command
        .as_ref()
        .filter(|command| command.is_discovery_query())
    {
        // The discovery queries read every running session's state and render
        // it here. They dispatch no command and never enter the routing layer
        // the action verbs use.
        return run_discovery(
            command,
            cli.remote_server_reference.as_deref(),
            loaded_app_config.find_app_config_layer(),
        );
    }

    if let Some(CliCommand::Debug { command }) = &cli.command {
        return run_debug(
            command,
            config::resolve_shared_sessions_base_directory_for_layer(
                loaded_app_config.find_app_config_layer(),
            )
            .as_deref(),
        );
    }

    if let Some(CliCommand::KillSession { session_reference }) = &cli.command {
        let session_end_report = match cli.remote_server_reference.as_deref() {
            Some(server_reference) => {
                targeting::kill_remote_session(server_reference, session_reference.as_ref())?
            }
            None => session_control::kill_session(
                session_reference.as_ref(),
                config::resolve_shared_sessions_base_directory_for_layer(
                    loaded_app_config.find_app_config_layer(),
                )
                .as_deref(),
            )?,
        };
        print!("{}", output::render_session_end_report(&session_end_report));
        return Ok(());
    }

    // `koshi --remote <server>`, with `--headless` or without, starts a session
    // on that machine.
    if cli.command.is_none() {
        if let Some(server_reference) = &cli.remote_server_reference {
            return join::run_start_with_remote(
                server_reference,
                cli.profile_name.as_deref(),
                cli.is_headless,
                loaded_app_config,
            );
        }
    }

    if cli.is_headless {
        // The session is created and left running with nothing attached. Its
        // id prints as `[SESSION ID]: <id>` on standard output.
        let runtime_directory = ipc_client::resolve_runtime_directory()?;
        let session_id = router_client::request_new_session(
            &runtime_directory,
            cli.profile_name.as_deref(),
            cli.should_allow_other_users.then_some(true),
            None,
        )?;
        println!("[SESSION ID]: {session_id}");
        return Ok(());
    }

    if cli.is_interactive_launch() {
        // The update offer runs before the terminal enters raw mode, and reads
        // its answer from plain standard input. The update check runs in a
        // background thread, and a failure never blocks the launch.
        updater::prompt_startup_update(&loaded_app_config.app_config_outcome);
        return koshi_client::app::run_default_client(
            cli.profile_name.as_deref(),
            loaded_app_config,
        );
    }

    // The in-session identity is read before any session verb dispatches: a
    // broken pane environment reports itself before any session is looked up.
    let in_session_context = InSessionContext::from_env()?;

    // Join is not an action verb: it dispatches here, outside the routing
    // layer. Typed inside a pane it moves that pane's client to
    // the named session, on this machine or on a saved server; typed outside
    // one it joins that session in this terminal.
    if let Some(CliCommand::Join {
        session_argument, ..
    }) = &cli.command
    {
        // With `--remote` the session is one of the named server. Typed outside
        // a pane, it is resolved and joined from this terminal.
        if let Some(server_reference) = &cli.remote_server_reference {
            return match in_session_context.as_ref() {
                Some(in_session_context) => render_command_result(
                    attach::switch_in_session_to_saved_server(
                        in_session_context,
                        server_reference,
                        session_argument.as_deref(),
                    )?,
                    None,
                ),
                None => join::run_join_with_remote(
                    server_reference,
                    session_argument.as_deref(),
                    loaded_app_config,
                ),
            };
        }
        return match in_session_context.as_ref() {
            Some(in_session_context) => render_command_result(
                attach::switch_in_session(
                    in_session_context,
                    session_argument.as_deref(),
                    loaded_app_config.find_app_config_layer(),
                )?,
                None,
            ),
            None => attach::attach_selected_session(session_argument.as_deref(), loaded_app_config),
        };
    }

    // Detach is not an action verb: it dispatches here, outside the routing
    // layer. Success prints nothing; a detach the session refuses
    // comes back as a rejected command.
    if let Some(CliCommand::Detach {
        detach_target,
        should_detach_all_clients,
    }) = &cli.command
    {
        let build_invalid_args_error = |detail| CliError::InvalidArgs { detail };
        let detach_target = match detach_target.as_deref() {
            Some(target_text) if *should_detach_all_clients => Some(DetachTarget::EveryClientOf(
                parse_session_reference(target_text).map_err(build_invalid_args_error)?,
            )),
            Some(target_text) => Some(
                DetachTarget::from_target_text(target_text).map_err(build_invalid_args_error)?,
            ),
            None => None,
        };
        let detach_result = match (detach_target, cli.remote_server_reference.as_deref()) {
            (Some(detach_target), Some(server_reference)) => {
                targeting::detach_remote_clients(server_reference, detach_target)?
            }
            (Some(detach_target), None) => session_control::detach_target_clients(
                &detach_target,
                config::resolve_shared_sessions_base_directory_for_layer(
                    loaded_app_config.find_app_config_layer(),
                )
                .as_deref(),
            )?,
            (None, Some(server_reference)) => {
                return Err(CliError::InvalidArgs {
                    detail: format!(
                        "`koshi detach --remote` needs an id. `koshi list-clients --remote {server_reference}` prints them"
                    ),
                });
            }
            (None, None) => {
                let (command_words, id_words, detach_command) = if *should_detach_all_clients {
                    ("koshi detach --all", "<session>", Command::DetachAll)
                } else {
                    (
                        "koshi detach",
                        "<id>",
                        Command::Detach(DetachArgs { client_id: None }),
                    )
                };
                let in_session_context =
                    in_session_context
                        .as_ref()
                        .ok_or_else(|| CliError::InvalidArgs {
                            detail: format!(
                                "bare {command_words} only works inside a koshi session. Outside one, use {command_words} {id_words}"
                            ),
                        })?;
                ipc_client::submit_in_session_command(in_session_context, detach_command)?
            }
        };
        return render_command_result(detach_result, None);
    }

    let cli_command = cli
        .command
        .as_ref()
        .expect("every verb that is not an action returned above");

    // The `koshi.kdl` layer gives `layout.new-pane-direction`: a pane-opening
    // verb given no `--direction` splits toward it, and the session holds no
    // direction of its own. It also gives `mouse.scroll-line-count`, the
    // lines `koshi actions run core:scroll-pane-up` scrolls. Other users'
    // sessions are looked up in the shared directory it names.
    let app_config_layer = loaded_app_config.into_app_config_layer();
    let shared_sessions_base_directory =
        config::resolve_shared_sessions_base_directory_for_layer(app_config_layer.as_ref());
    let client_config = config::resolve_client_config(app_config_layer);
    let new_pane_direction = client_config.layout.new_pane_direction;

    // `koshi actions run` resolves its action before any session is asked:
    // an action that is not registered, or that takes arguments, is refused
    // here.
    let actions_run_request = match cli_command {
        CliCommand::Actions {
            command:
                ActionsCommand::Run {
                    action_reference_text,
                    client_id,
                },
        } => Some(cli::build_actions_run_request(
            action_reference_text,
            *client_id,
            new_pane_direction,
            client_config.mouse.scroll_line_count,
        )?),
        _ => None,
    };

    // With `--remote` the target is picked from the sessions on the named
    // machine; the pane identity on this one is not read.
    let command_result = match &cli.remote_server_reference {
        Some(server_reference) => targeting::submit_remote(
            server_reference,
            cli_command,
            new_pane_direction,
            actions_run_request,
        )?,
        None => match targeting::resolve_command_route(
            cli_command,
            in_session_context.as_ref(),
            shared_sessions_base_directory.as_deref(),
        )? {
            Route::InSession => {
                let in_session_context =
                    in_session_context.expect("an in-session route needs the pane identity");
                match cli_command.build_session_request(
                    None,
                    new_pane_direction,
                    actions_run_request,
                ) {
                    SessionRequest::Command(action_command) => {
                        ipc_client::submit_in_session_command(&in_session_context, *action_command)?
                    }
                    SessionRequest::ClientAction(action_reference) => {
                        ipc_client::submit_in_session_client_action(
                            &in_session_context,
                            &action_reference,
                        )?
                    }
                }
            }
            Route::External {
                session_id,
                owner_user_id,
                issuing_pane_id,
            } => match cli_command.build_session_request(
                issuing_pane_id,
                new_pane_direction,
                actions_run_request,
            ) {
                SessionRequest::Command(action_command) => ipc_client::submit_external_command(
                    shared_sessions_base_directory.as_deref(),
                    session_id,
                    owner_user_id,
                    cli_command.get_source_client_id(),
                    *action_command,
                )?,
                SessionRequest::ClientAction(action_reference) => {
                    ipc_client::submit_external_client_action(
                        shared_sessions_base_directory.as_deref(),
                        session_id,
                        owner_user_id,
                        cli_command.get_source_client_id(),
                        &action_reference,
                    )?
                }
            },
        },
    };

    render_command_result(command_result, Some(cli_command))
}

/// Print an applied command's created ids, or surface its rejection.
fn render_command_result(
    command_result: CommandResult,
    command: Option<&CliCommand>,
) -> Result<(), CliError> {
    match command_result {
        CommandResult::Ok { emitted_events, .. } => {
            print!("{}", output::render_created_events(&emitted_events));
            Ok(())
        }
        CommandResult::Rejected { reason, help, .. } => {
            let help = match command {
                Some(command) => CliCommand::format_command_rejection_help(command, reason, help),
                None => help,
            };
            Err(CliError::CommandRejected { reason, help })
        }
    }
}

/// Start the router of `runtime_directory` when none runs and this machine
/// needs one: `running_session_count` is above 0, or remote access is on and
/// `app_config_layer` names a remote listen address. A router that does not
/// start is named on stderr.
fn start_missing_router(
    runtime_directory: &Path,
    running_session_count: usize,
    app_config_layer: Option<&PartialKoshiConfig>,
) {
    let is_remote_port_named = config::resolve_server_config(app_config_layer)
        .remote_listen_address
        .is_some();
    let is_router_needed = running_session_count > 0
        || is_remote_port_named
            && koshi_paths::resolve_data_directory()
                .is_some_and(|data_directory| is_remote_access_enabled(&data_directory));
    if !is_router_needed || router_client::is_router_running(runtime_directory) {
        return;
    }
    match router_client::start_router(runtime_directory) {
        Ok(_) => eprintln!("koshi: no router was running, so koshi started one."),
        Err(router_start_error) => {
            eprintln!(
                "{}",
                end_sentence(&format!(
                    "koshi: no router runs, and koshi could not start one: {router_start_error}"
                ))
            )
        }
    }
}

/// Serve a discovery query from live state: probe the running sessions the
/// query is scoped to, keep the rows it asked for, and print them.
///
/// A query scoped by session id asks that one session and reports it as not
/// running when nothing answers; one scoped by session name asks every
/// session and keeps the one that matches, refusing when two share the name.
/// An unscoped query spans every session: nothing running is an empty answer —
/// the header row alone — not an error.
///
/// A listing prints its rows and then reports a session that could not answer
/// as a failure. An `inspect` that finds its entity succeeds whatever the other
/// sessions answered.
///
/// With `--remote`, the sessions are the ones on that server that this machine's
/// secret reaches, and the server describes them in one request.
///
/// `list-sessions` also lists the sessions on the saved servers: a bare one
/// sweeps every saved server and appends each session that answered, named
/// under its server in the `server` column; `--remote <server>` lists that one
/// server's sessions alone. A saved server that refused, did not answer, or
/// holds no certificate fingerprint is named on stderr and its sessions are
/// left out; a refusal carries the sentence a dial to that server reports. Only
/// a session on this machine that could not answer fails the listing. A bare
/// one starts a missing router, as [`start_missing_router`] states. It also
/// names on stderr each runtime directory of koshi 0.1.0 and 0.2.0 that
/// sessions or koshi 0.1.0 windows still run from, as
/// [`format_previous_release_session_note`](updater::format_previous_release_session_note)
/// and
/// [`format_koshi_0_1_0_window_note`](updater::format_koshi_0_1_0_window_note)
/// word it.
fn run_discovery(
    command: &CliCommand,
    remote_server_reference: Option<&str>,
    app_config_layer: Option<&PartialKoshiConfig>,
) -> Result<(), CliError> {
    if let (CliCommand::ListSessions { output_format }, Some(remote_server_reference)) =
        (command, remote_server_reference)
    {
        let saved_server = remote_client::resolve_server(remote_server_reference)?;
        let remote_session_listing = remote_client::list_saved_server_sessions(&saved_server)?;
        let server_label = remote_client::format_saved_server_label(&saved_server);
        if let Some(unanswered_session_note) = remote_client::format_unanswered_session_note(
            &server_label,
            remote_session_listing.unanswered_session_count,
        ) {
            eprintln!(
                "{}",
                end_sentence(&format!("koshi: {unanswered_session_note}"))
            );
        }
        let session_rows: Vec<SessionRow> = remote_session_listing
            .session_rows
            .into_iter()
            .map(|remote_session_row| {
                SessionRow::from_remote_row(&remote_session_row, server_label.clone())
            })
            .collect();
        print!("{}", output::render_sessions(&session_rows, *output_format));
        return Ok(());
    }

    let discovered_sessions = match remote_server_reference {
        Some(server_reference) => targeting::fetch_remote_sessions(
            server_reference,
            command.get_discovery_session_reference(),
        )?,
        None => targeting::resolve_session_scope(
            &ipc_client::resolve_runtime_directory()?,
            config::resolve_shared_sessions_base_directory_for_layer(app_config_layer).as_deref(),
            command.get_discovery_session_reference(),
        )?,
    };
    let session_overviews = discovered_sessions.sessions.as_slice();

    let rendered_output = match command {
        CliCommand::ListSessions { output_format } => {
            let runtime_directory = ipc_client::resolve_runtime_directory()?;
            for previous_release_runtime_directory in updater::list_other_runtime_directories(
                koshi_paths::resolve_previous_release_runtime_directories(),
                &runtime_directory,
            ) {
                let server_count =
                    updater::count_previous_release_servers(&previous_release_runtime_directory);
                if let Some(session_note) = updater::format_previous_release_session_note(
                    &previous_release_runtime_directory,
                    server_count.session_count,
                ) {
                    eprintln!("{}", end_sentence(&format!("koshi: {session_note}")));
                }
                if let Some(window_note) = updater::format_koshi_0_1_0_window_note(
                    &previous_release_runtime_directory,
                    server_count.open_window_count,
                ) {
                    eprintln!("{}", end_sentence(&format!("koshi: {window_note}")));
                }
            }
            start_missing_router(
                &runtime_directory,
                discovered_sessions.count_own_sessions(),
                app_config_layer,
            );
            let mut session_rows = discovery::build_session_rows(&discovered_sessions);
            session_rows.extend(
                remote_client::list_saved_server_session_rows()
                    .session_rows
                    .into_iter()
                    .map(|(server_label, remote_session_row)| {
                        SessionRow::from_remote_row(&remote_session_row, server_label)
                    }),
            );
            output::render_sessions(&session_rows, *output_format)
        }
        CliCommand::ListTabs { output_format, .. } => output::render_tabs(
            &discovery::build_tab_rows(session_overviews),
            *output_format,
        ),
        CliCommand::ListPanes { output_format, .. } => output::render_panes(
            &discovery::build_pane_rows(session_overviews),
            *output_format,
        ),
        CliCommand::ListClients { output_format, .. } => output::render_clients(
            &discovery::build_client_rows(session_overviews),
            *output_format,
        ),
        CliCommand::Inspect { inspect_target } => match inspect_target {
            InspectTarget::Session {
                session_reference,
                output_format,
            } => {
                // The scope already resolved the named session, so the census
                // holds that one session; an empty census reports it as not
                // found.
                let session_overview =
                    session_overviews
                        .first()
                        .ok_or_else(|| CliError::SessionNotFound {
                            session_name: session_reference.to_string(),
                        })?;
                output::render_session(&session_overview.session, *output_format)
            }
            InspectTarget::Tab {
                tab_reference,
                output_format,
            } => {
                let tab_id = resolve_tab_reference(&discovered_sessions, tab_reference)?;
                output::render_tab(
                    &discovery::find_tab(&discovered_sessions, tab_id)?,
                    *output_format,
                )
            }
            InspectTarget::Pane {
                pane_id,
                output_format,
            } => output::render_pane(
                &discovery::find_pane(&discovered_sessions, *pane_id)?,
                *output_format,
            ),
            InspectTarget::Client {
                client_id,
                output_format,
            } => output::render_client(
                &discovery::find_client(&discovered_sessions, *client_id)?,
                *output_format,
            ),
        },
        _ => unreachable!("checked to be a discovery query above"),
    };
    print!("{rendered_output}");

    // Every discovery query other than an `inspect` is a listing.
    let is_listing_query = !matches!(command, CliCommand::Inspect { .. });
    match discovered_sessions.find_incomplete_listing_error() {
        Some(incomplete_listing_error) if is_listing_query => Err(incomplete_listing_error),
        _ => Ok(()),
    }
}

/// Serve a `koshi debug` dump from live state. Other users' sessions are
/// looked up in `shared_sessions_base_directory`, the shared directory the
/// `koshi.kdl` read at this process's start names.
fn run_debug(
    command: &DebugCommand,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<(), CliError> {
    match command {
        DebugCommand::DumpState { output_format } => {
            run_dump_state(*output_format, shared_sessions_base_directory)
        }
        DebugCommand::DumpLayout {
            tab_reference,
            output_format,
        } => run_dump_layout(
            tab_reference.as_ref(),
            *output_format,
            shared_sessions_base_directory,
        ),
        DebugCommand::Events {
            event_age_limit,
            event_name_filter,
            output_format,
        } => run_debug_events(
            *event_age_limit,
            event_name_filter.as_deref(),
            *output_format,
            shared_sessions_base_directory,
        ),
    }
}

/// Print every running session's full record, with each pane's command
/// arguments hidden.
///
/// Prints every session it reached, then fails when one could not answer.
fn run_dump_state(
    output_format: OutputFormat,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let mut discovered_sessions =
        discovery::fetch_all_session_overviews(&runtime_directory, shared_sessions_base_directory);
    discovery::print_gap_notes(&discovered_sessions.gap_notes);
    discovery::redact_pane_commands(&mut discovered_sessions.sessions);
    print!(
        "{}",
        output::render_dump_state(&discovered_sessions.sessions, output_format)
    );
    match discovered_sessions.find_incomplete_listing_error() {
        Some(incomplete_listing_error) => Err(incomplete_listing_error),
        None => Ok(()),
    }
}

/// Serve a `koshi debug dump-layout` from live state: find the sessions in
/// scope, ask each for its layout, up to
/// [`MAX_SESSIONS_ASKED_AT_ONCE`](ipc_client::MAX_SESSIONS_ASKED_AT_ONCE) at
/// the same time, and print them.
///
/// `--tab` naming no running tab fails the lookup, and so does a tab that
/// closes between that lookup and the session's answer. A session that refuses
/// the layout request fails the command before anything prints; a session that
/// was listening but could not be probed fails it after everything prints.
fn run_dump_layout(
    tab_reference: Option<&TabReference>,
    output_format: OutputFormat,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let discovered_sessions =
        targeting::resolve_session_scope(&runtime_directory, shared_sessions_base_directory, None)?;

    let tab_layouts = match tab_reference {
        Some(tab_reference) => {
            let tab_id = resolve_tab_reference(&discovered_sessions, tab_reference)?;
            let session_id = discovery::find_tab(&discovered_sessions, tab_id)?.session_id;
            vec![ipc_client::fetch_layout(
                &runtime_directory,
                shared_sessions_base_directory,
                session_id,
                Some(tab_id),
            )?]
        }
        None => ipc_client::ask_sessions_at_once(
            &discovered_sessions.sessions,
            None,
            |session_overview| {
                ipc_client::fetch_layout(
                    &runtime_directory,
                    shared_sessions_base_directory,
                    session_overview.session.session_id,
                    None,
                )
            },
        )
        .into_iter()
        .collect::<Result<Vec<_>, CliError>>()?,
    };
    print!("{}", output::render_layouts(&tab_layouts, output_format));

    match discovered_sessions.find_incomplete_listing_error() {
        Some(incomplete_listing_error) => Err(incomplete_listing_error),
        None => Ok(()),
    }
}

/// Serve a `koshi debug events` from live state: find the sessions in scope,
/// ask each for its recent events, up to
/// [`MAX_SESSIONS_ASKED_AT_ONCE`](ipc_client::MAX_SESSIONS_ASKED_AT_ONCE) at
/// the same time, narrow them, and print them.
///
/// `since_duration` keeps the events recorded within that much of now, and
/// keeps every event when it reaches back further than the clock can
/// represent. `event_name_filter` keeps the events whose name contains that
/// text, matched ignoring case. Both absent keeps every event the session
/// remembers.
///
/// A session that refuses the request fails the command before anything
/// prints; a session that was listening but could not be probed fails it after
/// everything prints.
fn run_debug_events(
    since_duration: Option<Duration>,
    event_name_filter: Option<&str>,
    output_format: OutputFormat,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let discovered_sessions =
        targeting::resolve_session_scope(&runtime_directory, shared_sessions_base_directory, None)?;
    let oldest_event_time = output::compute_oldest_event_time(SystemTime::now(), since_duration);

    let session_events =
        ipc_client::ask_sessions_at_once(&discovered_sessions.sessions, None, |session_overview| {
            let recent_events = ipc_client::fetch_recent_events(
                &runtime_directory,
                shared_sessions_base_directory,
                session_overview.session.session_id,
            )?;
            Ok(output::SessionEvents {
                session_id: session_overview.session.session_id,
                session_name: session_overview.session.session_name.clone(),
                recent_events: output::filter_recent_events(
                    recent_events,
                    oldest_event_time,
                    event_name_filter,
                ),
            })
        })
        .into_iter()
        .collect::<Result<Vec<_>, CliError>>()?;
    print!(
        "{}",
        output::render_recent_events(&session_events, output_format)
    );

    match discovered_sessions.find_incomplete_listing_error() {
        Some(incomplete_listing_error) => Err(incomplete_listing_error),
        None => Ok(()),
    }
}

/// Serve a `koshi actions list` or `koshi actions explain` query from the
/// static action table: print the rendered answer, or report an unknown
/// action name. `None` for `actions run`, which asks a session.
fn run_actions_query(command: &ActionsCommand) -> Option<Result<(), CliError>> {
    match command {
        ActionsCommand::List { output_format } => {
            print!("{}", output::render_actions_list(*output_format));
            Some(Ok(()))
        }
        ActionsCommand::Explain {
            action_reference_text,
            output_format,
        } => match output::render_action_explain(action_reference_text, *output_format) {
            Some(rendered_output) => {
                print!("{rendered_output}");
                Some(Ok(()))
            }
            None => Some(Err(CliError::UnknownAction {
                action_name: action_reference_text.clone(),
            })),
        },
        ActionsCommand::Run { .. } => None,
    }
}

/// Serve a `koshi keys` query from the offline keymap view: the user's
/// keybinding file folded onto the built-in defaults. No running session is
/// asked.
fn run_keys_query(command: &KeysCommand) -> Result<(), CliError> {
    match command {
        KeysCommand::List {
            input_mode_name,
            scope,
            output_format,
        } => {
            let keymap_view = keymap::load_keymap_view();
            warn_keymap_reverted(&keymap_view);
            print!(
                "{}",
                output::render_keys_list(
                    &keymap_view,
                    input_mode_name.as_deref(),
                    *scope,
                    *output_format,
                )
            );
            Ok(())
        }
        KeysCommand::Describe {
            key_sequence_text,
            output_format,
        } => {
            let keymap_view = keymap::load_keymap_view();
            warn_keymap_reverted(&keymap_view);
            match output::render_keys_describe(&keymap_view, key_sequence_text, *output_format) {
                Ok(Some(rendered_output)) => {
                    print!("{rendered_output}");
                    Ok(())
                }
                Ok(None) => Err(CliError::UnboundKey {
                    key_sequence_text: key_sequence_text.clone(),
                }),
                Err(parse_error_detail) => Err(CliError::InvalidArgs {
                    detail: parse_error_detail,
                }),
            }
        }
        KeysCommand::Conflicts { output_format } => {
            // The whole answer prints, then a verdict other than `apply`
            // exits 2. Such a verdict always carries the file's path.
            let keymap_view = keymap::load_keymap_view();
            print!(
                "{}",
                output::render_keys_conflicts(&keymap_view, *output_format)
            );
            match keymap_view.user_keybinding_file_path {
                Some(keybinding_file_path)
                    if keymap_view.keymap_verdict != KeymapVerdict::Apply =>
                {
                    Err(CliError::InvalidKeybindingFile {
                        keybinding_file_path: keybinding_file_path.display().to_string(),
                    })
                }
                _ => Ok(()),
            }
        }
        KeysCommand::Validate {
            keybinding_file_path,
            output_format,
        } => {
            let validation_outcome = keymap::validate_keybinding_file(keybinding_file_path)
                .map_err(|read_error| CliError::InvalidArgs {
                    detail: format!(
                        "cannot read {}: {read_error}",
                        keybinding_file_path.display()
                    ),
                })?;
            print!(
                "{}",
                output::render_keys_validate(&validation_outcome, *output_format)
            );
            if output::is_validation_applicable(&validation_outcome) {
                Ok(())
            } else {
                Err(CliError::InvalidKeybindingFile {
                    keybinding_file_path: keybinding_file_path.display().to_string(),
                })
            }
        }
    }
}

/// Warn on stderr when the user's keybinding file exists but was not admitted:
/// `koshi: keybinding file <path> ignored: <error>` for a file that could not
/// be loaded, or a note that the file conflicts and the built-in defaults are
/// shown.
fn warn_keymap_reverted(keymap_view: &KeymapView) {
    if let (Some(user_keybinding_file_path), Some(keybinding_file_error_message)) = (
        &keymap_view.user_keybinding_file_path,
        &keymap_view.keybinding_file_error_message,
    ) {
        eprintln!(
            "{}",
            end_sentence(&format!(
                "koshi: keybinding file {} ignored: {keybinding_file_error_message}",
                user_keybinding_file_path.display()
            ))
        );
    } else if keymap_view.keymap_verdict != KeymapVerdict::Apply {
        eprintln!(
            "koshi: the keybinding file is not applied, because its bindings conflict. The built-in bindings show. Run `koshi keys conflicts` to see each conflict."
        );
    }
}
