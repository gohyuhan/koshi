//! Open one received viewer target on the terminal that runs this client.

use std::ffi::OsStr;
use std::path::PathBuf;

use koshi_host::viewer_opener::{
    open_target_with_system_viewer, SystemViewerOpenError, SystemViewerOpenOptions,
    SystemViewerTarget,
};
use koshi_ipc::protocol::{
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};

/// Open `targets` in order on this terminal and return the outcome.
#[must_use]
pub fn open_on_viewer(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
) -> ViewerOpenOutcome {
    open_on_viewer_with_path(targets, options, std::env::var_os("PATH").as_deref())
}

fn open_on_viewer_with_path(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    path_entries: Option<&OsStr>,
) -> ViewerOpenOutcome {
    let system_options = SystemViewerOpenOptions {
        application_name: options.application_name.clone(),
        is_revealed: options.is_revealed,
        is_new_instance: options.is_new_instance,
        is_in_background: options.is_in_background,
    };
    for target in targets {
        let system_target = match target {
            ViewerOpenTarget::Url { url } => SystemViewerTarget::Url(url.clone()),
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                if cfg!(windows) {
                    return ViewerOpenOutcome::Refused {
                        failed_target: target.clone(),
                        refusal: ViewerOpenRefusal::WrongTargetKind,
                    };
                }
                SystemViewerTarget::Path(build_viewer_path(path_names))
            }
        };
        if let Err(open_error) =
            open_target_with_system_viewer(&system_target, &system_options, path_entries)
        {
            let refusal = match open_error {
                SystemViewerOpenError::MissingOpener { .. } => ViewerOpenRefusal::MissingOpener,
                SystemViewerOpenError::OpenFailed { .. } => ViewerOpenRefusal::OpenFailed,
            };
            return ViewerOpenOutcome::Refused {
                failed_target: target.clone(),
                refusal,
            };
        }
    }
    ViewerOpenOutcome::Opened
}

fn build_viewer_path(path_names: &[String]) -> PathBuf {
    let mut path = PathBuf::from("/");
    for path_name in path_names {
        path.push(path_name);
    }
    path
}

#[cfg(test)]
mod tests;
