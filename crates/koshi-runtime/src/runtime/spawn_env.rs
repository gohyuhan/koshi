//! The in-session environment for spawned panes.
//!
//! Every pane's child process receives a set of `KOSHI_*` variables naming
//! the session, client, and pane it lives in, plus the control-socket
//! address of its session. A `koshi` CLI run inside the pane reads them to
//! tell it is in a koshi session and to reach that session's socket.
//! [`add_koshi_environment`] adds that set to the spec's environment overlay
//! right before launch. On Linux and macOS, it also puts the session's folder
//! of stand-in viewer tools first on the pane's `PATH`, and sets `BROWSER` to
//! the folder's `xdg-open` when the overlay and this process set no `BROWSER`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use koshi_core::ids::{ClientId, PaneId, SessionId};
#[cfg(unix)]
use koshi_ipc::endpoint::resolve_viewer_tool_directory_path;
use koshi_ipc::endpoint::{compute_socket_address, compute_viewer_socket_environment_value};

/// Add the `KOSHI_*` identity variables for one pane spawn to
/// `environment_variables`, the spawn spec's environment overlay.
///
/// Always present: `KOSHI=1` (the in-session marker), `KOSHI_SESSION_ID`,
/// and `KOSHI_PANE_ID`. Present when known: `KOSHI_CLIENT_ID` (the client
/// designated to view the pane at spawn — a pane created with no designated
/// client carries none) and `KOSHI_SOCKET` (the session's control-socket
/// address, resolved from `runtime_directory_path` through
/// [`compute_socket_address`]; a machine with no resolvable runtime directory path carries
/// none). Ids render in their prefixed `Display` form
/// (`session-<uuid>`, `client-<uuid>`, `pane-<uuid>`).
///
/// On Linux and macOS, a known `runtime_directory_path` also puts the
/// session's stand-in viewer tool folder
/// ([`resolve_viewer_tool_directory_path`]) first on the `PATH` in
/// `environment_variables`, as
/// [`put_viewer_tool_directory_first_on_path`] states. The same call sets
/// `BROWSER` to `<viewer tool folder>/xdg-open` when `environment_variables`
/// holds no `BROWSER` and `inherited_browser` is `None`. On Windows, a
/// `runtime_directory_path` changes no
/// `PATH` and no `BROWSER`.
///
/// The values are fixed at spawn: a client that detaches afterwards leaves the
/// variable holding the spawn-time id.
pub(crate) fn add_koshi_environment(
    environment_variables: &mut BTreeMap<String, String>,
    session_id: SessionId,
    client_id: Option<ClientId>,
    pane_id: PaneId,
    runtime_directory_path: Option<&Path>,
    #[cfg_attr(windows, allow(unused_variables))] inherited_browser: Option<&OsStr>,
) {
    environment_variables.insert("KOSHI".to_string(), "1".to_string());
    environment_variables.insert("KOSHI_SESSION_ID".to_string(), session_id.to_string());
    if let Some(client_id) = client_id {
        environment_variables.insert("KOSHI_CLIENT_ID".to_string(), client_id.to_string());
    }
    environment_variables.insert("KOSHI_PANE_ID".to_string(), pane_id.to_string());
    let Some(runtime_directory_path) = runtime_directory_path else {
        return;
    };
    environment_variables.insert(
        "KOSHI_SOCKET".to_string(),
        compute_socket_address(runtime_directory_path, session_id),
    );
    #[cfg(unix)]
    {
        let viewer_tool_directory =
            resolve_viewer_tool_directory_path(runtime_directory_path, session_id);
        put_viewer_tool_directory_first_on_path(environment_variables, &viewer_tool_directory);
        if !environment_variables.contains_key("BROWSER") && inherited_browser.is_none() {
            if let Some(viewer_tool_directory) = viewer_tool_directory.to_str() {
                environment_variables.insert(
                    "BROWSER".to_string(),
                    format!("{viewer_tool_directory}/xdg-open"),
                );
            }
        }
    }
}

/// Put the fixed viewer socket path of each bound variable into
/// `environment_variables`. A variable whose fixed path is not bound or is
/// too long is removed, so the pane holds no value for it.
pub(crate) fn add_viewer_socket_environment(
    environment_variables: &mut BTreeMap<String, String>,
    environment_variable_removals: &mut BTreeSet<String>,
    session_id: SessionId,
    runtime_directory_path: Option<&Path>,
    viewer_socket_bindings: &[(String, bool)],
) {
    for (variable_name, is_bound) in viewer_socket_bindings {
        if !is_bound {
            environment_variables.remove(variable_name);
            environment_variable_removals.insert(variable_name.clone());
            continue;
        }
        let socket_value = runtime_directory_path.and_then(|runtime_directory_path| {
            compute_viewer_socket_environment_value(
                runtime_directory_path,
                session_id,
                variable_name,
            )
        });
        match socket_value {
            Some(socket_value) => {
                environment_variable_removals.remove(variable_name);
                environment_variables.insert(variable_name.clone(), socket_value);
            }
            None => {
                environment_variables.remove(variable_name);
                environment_variable_removals.insert(variable_name.clone());
            }
        }
    }
}

/// Put `viewer_tool_directory` first on the `PATH` in
/// `environment_variables`: in front of the `PATH` that
/// `environment_variables` holds, else in front of this process's `PATH`.
///
/// `PATH` stays as it is when that `PATH` is not set, is empty, or is not
/// UTF-8, and when `viewer_tool_directory` is not UTF-8 or holds a `:`.
///
/// Example: `/run/koshi/session-<uuid>.viewer-tools` and the `PATH`
/// `/usr/bin:/bin` give `/run/koshi/session-<uuid>.viewer-tools:/usr/bin:/bin`.
#[cfg(unix)]
fn put_viewer_tool_directory_first_on_path(
    environment_variables: &mut BTreeMap<String, String>,
    viewer_tool_directory: &Path,
) {
    let Some(viewer_tool_directory) = viewer_tool_directory.to_str() else {
        return;
    };
    if viewer_tool_directory.contains(':') {
        return;
    }
    let base_path = match environment_variables.get("PATH") {
        Some(spec_path) => spec_path.clone(),
        None => match std::env::var("PATH") {
            Ok(server_path) => server_path,
            Err(_) => return,
        },
    };
    if base_path.is_empty() {
        return;
    }
    environment_variables.insert(
        "PATH".to_string(),
        format!("{viewer_tool_directory}:{base_path}"),
    );
}

#[cfg(test)]
mod tests;
