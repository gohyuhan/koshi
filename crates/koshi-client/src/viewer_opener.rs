//! Open one received viewer target on the terminal that runs this client.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use koshi_host::viewer_opener::{
    open_target_with_system_viewer, SystemViewerOpenError, SystemViewerOpenOptions,
    SystemViewerTarget,
};
use koshi_ipc::protocol::{
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::ipc_client;
use koshi_link::router_client::submit_router_request;

/// Open `targets` in order on this terminal and return the outcome.
///
/// A file or folder target on Unix resolves under the session-folder mount of
/// `server_address`. A file or folder target with no server address is refused
/// with [`ViewerOpenRefusal::SessionFolderUnavailable`].
#[must_use]
pub fn open_on_viewer(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    server_address: Option<&str>,
) -> ViewerOpenOutcome {
    open_on_viewer_with_path(
        targets,
        options,
        server_address,
        std::env::var_os("PATH").as_deref(),
        &resolve_viewer_session_folder_mount_path,
    )
}

fn open_on_viewer_with_path(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    server_address: Option<&str>,
    path_entries: Option<&OsStr>,
    resolve_mount_path: &dyn Fn(&str) -> Result<PathBuf, ViewerOpenRefusal>,
) -> ViewerOpenOutcome {
    let system_options = SystemViewerOpenOptions {
        application_name: options.application_name.clone(),
        is_revealed: options.is_revealed,
        is_new_instance: options.is_new_instance,
        is_in_background: options.is_in_background,
    };
    let mut resolved_mount_path: Option<PathBuf> = None;
    for target in targets {
        let system_target = match target {
            ViewerOpenTarget::Url { url } => SystemViewerTarget::Url(url.clone()),
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                if cfg!(windows) {
                    return refusal_outcome(target, ViewerOpenRefusal::WrongTargetKind);
                }
                let mount_path = if let Some(mount_path) = &resolved_mount_path {
                    mount_path.clone()
                } else {
                    let Some(server_address) = server_address else {
                        return refusal_outcome(
                            target,
                            ViewerOpenRefusal::SessionFolderUnavailable,
                        );
                    };
                    match resolve_mount_path(server_address) {
                        Ok(mount_path) => {
                            resolved_mount_path = Some(mount_path.clone());
                            mount_path
                        }
                        Err(refusal) => return refusal_outcome(target, refusal),
                    }
                };
                SystemViewerTarget::Path(build_viewer_path(&mount_path, path_names))
            }
        };
        if let Err(open_error) =
            open_target_with_system_viewer(&system_target, &system_options, path_entries)
        {
            let refusal = match open_error {
                SystemViewerOpenError::MissingOpener { .. } => ViewerOpenRefusal::MissingOpener,
                SystemViewerOpenError::OpenFailed { .. } => ViewerOpenRefusal::OpenFailed,
            };
            return refusal_outcome(target, refusal);
        }
    }
    ViewerOpenOutcome::Opened
}

fn refusal_outcome(target: &ViewerOpenTarget, refusal: ViewerOpenRefusal) -> ViewerOpenOutcome {
    ViewerOpenOutcome::Refused {
        failed_target: target.clone(),
        refusal,
    }
}

fn build_viewer_path(mount_path: &Path, path_names: &[String]) -> PathBuf {
    let mut path = mount_path.to_path_buf();
    for path_name in path_names {
        path.push(path_name);
    }
    path
}

fn resolve_viewer_session_folder_mount_path(
    server_address: &str,
) -> Result<PathBuf, ViewerOpenRefusal> {
    let runtime_directory = ipc_client::resolve_runtime_directory()
        .map_err(|_| ViewerOpenRefusal::SessionFolderUnavailable)?;
    let router_result = submit_router_request(
        &runtime_directory,
        RouterRequestKind::OpenSessionFolder {
            server_reference: server_address.to_string(),
        },
    )
    .map_err(|_| ViewerOpenRefusal::SessionFolderUnavailable)?;
    match router_result {
        RouterResult::SessionFolderOpened { mount_path } => Ok(mount_path),
        _ => Err(ViewerOpenRefusal::SessionFolderUnavailable),
    }
}

#[cfg(test)]
mod tests;
