//! Process-level session commands served without an attached pane.

use std::path::Path;

use koshi_core::command::{CommandResult, SessionEndReport};
use koshi_core::command_target::{DetachTarget, SessionReference};
use koshi_core::discovery::ServerVersionReport;
use koshi_link::discovery::print_gap_notes;
use koshi_link::error::CliError;
use koshi_link::ipc_client;
use koshi_link::server_versions::list_server_version_rows;
use koshi_link::session_end::end_session;
use koshi_link::targeting::{resolve_detach_target, resolve_session_address};

use crate::targeting::fetch_all_sessions_and_print_gaps;

/// End the session named by `session_reference`, or the only running session when
/// absent, through [`end_session`]. An id, or `<user id>/<session id>`, goes
/// straight to that session; a name is resolved against every running session
/// first.
///
/// From the start, this process ignores `SIGHUP`, `SIGINT` and `SIGQUIT`, or
/// Ctrl+C on Windows, through
/// [`ignore_terminal_signals`](koshi_host::process_tree::ignore_terminal_signals).
///
/// `shared_sessions_base_directory` is the shared directory the `koshi.kdl`
/// layer the caller read at this process's start names, as
/// [`resolve_shared_sessions_base_directory_for_layer`](koshi_link::config::resolve_shared_sessions_base_directory_for_layer)
/// gives it. `None` looks up only this user's sessions.
pub fn kill_session(
    session_reference: Option<&SessionReference>,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<SessionEndReport, CliError> {
    koshi_host::process_tree::ignore_terminal_signals();
    kill_session_in_runtime_directory(
        &ipc_client::resolve_runtime_directory()?,
        shared_sessions_base_directory,
        session_reference,
    )
}

/// [`kill_session`] against an explicit runtime directory, with
/// `shared_sessions_base_directory` naming where other users' sessions are
/// looked up.
fn kill_session_in_runtime_directory(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    session_reference: Option<&SessionReference>,
) -> Result<SessionEndReport, CliError> {
    let (session_id, owner_user_id) =
        resolve_session_address(session_reference, "koshi kill-session <name>", || {
            fetch_all_sessions_and_print_gaps(runtime_directory, shared_sessions_base_directory)
        })?;
    end_session(
        runtime_directory,
        shared_sessions_base_directory,
        session_id,
        owner_user_id,
    )
}

/// Detach the clients `detach_target` names, leaving their session running and
/// its panes untouched. [`resolve_detach_target`] picks the session and the
/// command it is sent.
///
/// `shared_sessions_base_directory` is the shared directory the `koshi.kdl`
/// layer the caller read at this process's start names, as
/// [`resolve_shared_sessions_base_directory_for_layer`](koshi_link::config::resolve_shared_sessions_base_directory_for_layer)
/// gives it. `None` looks up only this user's sessions.
pub fn detach_target_clients(
    detach_target: &DetachTarget,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<CommandResult, CliError> {
    detach_target_clients_in_runtime_directory(
        &ipc_client::resolve_runtime_directory()?,
        shared_sessions_base_directory,
        detach_target,
    )
}

/// [`detach_target_clients`] against an explicit runtime directory, with
/// `shared_sessions_base_directory` naming where other users' sessions are
/// looked up.
fn detach_target_clients_in_runtime_directory(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    detach_target: &DetachTarget,
) -> Result<CommandResult, CliError> {
    let (session_id, owner_user_id, detach_command) = resolve_detach_target(detach_target, || {
        fetch_all_sessions_and_print_gaps(runtime_directory, shared_sessions_base_directory)
    })?;
    ipc_client::submit_external_command_via_runtime_directory(
        runtime_directory,
        shared_sessions_base_directory,
        session_id,
        owner_user_id,
        None,
        detach_command,
    )
}

/// The builds the koshi servers of this machine run, as
/// [`list_server_version_rows`] gathers them: the session `session_reference`
/// names, or for `None` the router and every session. Each server that did not
/// answer and each part of the listing that was not asked prints one line on
/// stderr.
///
/// `shared_sessions_base_directory` is the shared directory the `koshi.kdl`
/// layer the caller read at this process's start names, as
/// [`resolve_shared_sessions_base_directory_for_layer`](koshi_link::config::resolve_shared_sessions_base_directory_for_layer)
/// gives it. `None` looks up only this user's sessions.
///
/// # Errors
/// What [`resolve_session_address`] gives for `session_reference`.
pub fn list_server_versions(
    session_reference: Option<&SessionReference>,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<ServerVersionReport, CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let session_address = match session_reference {
        Some(session_reference) => Some(resolve_session_address(
            Some(session_reference),
            "koshi server-version --session <name>",
            || {
                fetch_all_sessions_and_print_gaps(
                    &runtime_directory,
                    shared_sessions_base_directory,
                )
            },
        )?),
        None => None,
    };
    let version_report = list_server_version_rows(
        &runtime_directory,
        shared_sessions_base_directory,
        session_address,
    );
    print_gap_notes(&version_report.gap_notes);
    Ok(version_report)
}

#[cfg(test)]
mod tests;
