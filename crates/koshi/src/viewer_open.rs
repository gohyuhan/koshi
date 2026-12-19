//! `koshi open`: check the targets, ask the pane's session to open them on the
//! pane's receiving terminal, and open them on this machine when the session
//! handles them locally.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use koshi_core::text::parse_file_url;
use koshi_host::viewer_opener::{
    find_unsupported_viewer_open_option, open_target_with_system_viewer, SystemViewerOpenError,
    SystemViewerOpenOptions, SystemViewerTarget,
};
use koshi_ipc::protocol::{
    find_url_scheme, ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client::submit_in_session_open_on_viewer;

use koshi_core::ids::ClientId;

/// Run `koshi open` with `target_arguments` and `client_id`.
///
/// # Errors
/// [`CliError::InvalidArgs`] outside a pane, and [`CliError::Runtime`] for a
/// target that cannot be classified, a refusal from the session, or a local
/// opener that fails.
pub fn run_open_command(
    target_arguments: &[String],
    client_id: Option<ClientId>,
) -> Result<(), CliError> {
    let in_session_context = match InSessionContext::from_env()? {
        Some(in_session_context) => in_session_context,
        None => {
            return Err(CliError::InvalidArgs {
                detail: "koshi open needs a koshi pane".to_string(),
            })
        }
    };
    let targets = target_arguments
        .iter()
        .map(|target_argument| build_viewer_open_target(target_argument))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|detail| CliError::Runtime { detail })?;
    let options = ViewerOpenOptions::default();
    let targets_for_local = targets.clone();
    match submit_in_session_open_on_viewer(
        &in_session_context,
        in_session_context.pane_id,
        client_id,
        targets,
        options.clone(),
    )? {
        ViewerOpenOutcome::Opened => Ok(()),
        ViewerOpenOutcome::Refused {
            refusal: ViewerOpenRefusal::HandledLocally,
            ..
        } => run_local_opener(&targets_for_local, &options),
        ViewerOpenOutcome::Refused { refusal, .. } => Err(CliError::Runtime {
            detail: format_viewer_open_refusal(&refusal),
        }),
    }
}

/// The [`ViewerOpenTarget`] for one command-line target: a URL
/// ([`find_url_scheme`]), or the file or folder at `target_argument` on this
/// machine. A `file://` URL names the file or folder at its percent-decoded
/// path. Its host is empty, `localhost` or the name of this machine.
///
/// # Errors
/// The reason text when `target_argument` is not a URL and names no file or
/// folder, is not valid UTF-8, or is a `file` URL with no path, a path that
/// does not decode, or another host.
pub fn build_viewer_open_target(target_argument: &str) -> Result<ViewerOpenTarget, String> {
    let Some(url_scheme) = find_url_scheme(target_argument) else {
        return build_viewer_open_target_from_path(Path::new(target_argument));
    };
    if url_scheme.eq_ignore_ascii_case("file") {
        let file_path_text = parse_local_file_url_path(
            target_argument,
            koshi_pty::working_directory::get_local_hostname().as_deref(),
        )?;
        return build_viewer_open_target_from_path(Path::new(&file_path_text));
    }
    Ok(ViewerOpenTarget::Url {
        url: target_argument.to_string(),
    })
}

/// The path of the `file://` URL `file_url` on this machine, percent-decoded
/// ([`parse_file_url`]): its host is empty, `localhost`, or
/// `local_hostname`, the name of this machine. On Windows a path such as
/// `/C:/Users/x` gives `C:/Users/x`.
///
/// Example: `file://desk/home/user/my%20notes.md` on the machine `desk` gives
/// `/home/user/my notes.md`.
///
/// # Errors
/// `<url> is not a file URL` for a URL with no path or a path that does not
/// decode, and `<url> names the machine <host>; koshi open opens files of this
/// machine` for another host.
fn parse_local_file_url_path(
    file_url: &str,
    local_hostname: Option<&str>,
) -> Result<String, String> {
    let Some((url_host, decoded_path)) = parse_file_url(file_url) else {
        return Err(format!("{file_url} is not a file URL"));
    };
    let is_local_host = url_host.is_empty()
        || url_host.eq_ignore_ascii_case("localhost")
        || local_hostname
            .is_some_and(|local_hostname| url_host.eq_ignore_ascii_case(local_hostname));
    if !is_local_host {
        return Err(format!(
            "{file_url} names the machine {url_host}; koshi open opens files of this machine"
        ));
    }
    let decoded_path_bytes = decoded_path.as_bytes();
    let is_drive_path = cfg!(windows)
        && decoded_path_bytes.len() >= 3
        && decoded_path_bytes[1].is_ascii_alphabetic()
        && decoded_path_bytes[2] == b':';
    if is_drive_path {
        return Ok(decoded_path[1..].to_string());
    }
    Ok(decoded_path)
}

fn build_viewer_open_target_from_path(target_path: &Path) -> Result<ViewerOpenTarget, String> {
    let absolute_path = std::path::absolute(target_path)
        .map_err(|io_error| format!("{} cannot be resolved: {io_error}", target_path.display()))?;
    let canonical_path = std::fs::canonicalize(&absolute_path).map_err(|canonicalize_error| {
        format!(
            "{} is not a file or a folder: {canonicalize_error}",
            absolute_path.display()
        )
    })?;
    let metadata = std::fs::metadata(&canonical_path).map_err(|metadata_error| {
        format!(
            "{} is not a file or a folder: {metadata_error}",
            canonical_path.display()
        )
    })?;
    let path_names = build_path_names(&canonical_path)?;
    if !is_valid_path_names_start(&path_names) {
        return Err(format!(
            "{} is not a file or a folder",
            canonical_path.display()
        ));
    }
    if metadata.is_file() {
        Ok(ViewerOpenTarget::File { path_names })
    } else if metadata.is_dir() {
        Ok(ViewerOpenTarget::Folder { path_names })
    } else {
        Err(format!(
            "{} is not a file or a folder",
            absolute_path.display()
        ))
    }
}

fn is_valid_path_names_start(path_names: &[String]) -> bool {
    if cfg!(windows) {
        path_names.first().is_some_and(|path_name| {
            path_name.len() == 1 && path_name.as_bytes()[0].is_ascii_alphabetic()
        })
    } else {
        true
    }
}

/// The root-relative path components of `path`.
///
/// A Windows drive prefix becomes its upper-case drive letter.
///
/// # Errors
/// The target's text when a path component is not valid UTF-8, or when a
/// Windows path has a prefix other than a drive name.
fn build_path_names(path: &Path) -> Result<Vec<String>, String> {
    let mut path_names: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_characters = drive_text.chars();
                let drive_name = match (drive_text_characters.next(), drive_text_characters.next())
                {
                    (Some(drive_letter), Some(':')) if drive_text_characters.next().is_none() => {
                        drive_letter.to_ascii_uppercase().to_string()
                    }
                    _ => return Err(format!("{} has an unsupported path prefix", path.display())),
                };
                path_names.push(drive_name);
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if !path_names.is_empty() {
                    path_names.pop();
                }
            }
            Component::Normal(name) => {
                let Some(name_text) = name.to_str() else {
                    return Err(format!("{} is not valid UTF-8", path.display()));
                };
                path_names.push(name_text.to_string());
            }
        }
    }
    Ok(path_names)
}

/// The reason text for a refusal: `refusal` describes the outcome.
pub fn format_viewer_open_refusal(refusal: &ViewerOpenRefusal) -> String {
    match refusal {
        ViewerOpenRefusal::NoReceivingTerminal => {
            "no attached terminal can open the target".to_string()
        }
        ViewerOpenRefusal::AmbiguousReceivingTerminal {
            candidate_client_ids,
        } => {
            let candidate_text = candidate_client_ids
                .iter()
                .map(ClientId::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "several terminals can open the target: {candidate_text}; name one with \
                 --client <id>"
            )
        }
        ViewerOpenRefusal::HandledLocally => "the session handled the target locally".to_string(),
        ViewerOpenRefusal::ReceivingTerminalDisconnected => {
            "the receiving terminal left the session".to_string()
        }
        ViewerOpenRefusal::Denied => {
            "the receiving terminal does not allow koshi to open on it; allow-remote-actions"
                .to_string()
        }
        ViewerOpenRefusal::MissingOpener => {
            "the receiving terminal has no program that opens links (xdg-open)".to_string()
        }
        ViewerOpenRefusal::WrongTargetKind => {
            "the receiving terminal cannot open a file or a folder; run koshi download to bring a copy"
                .to_string()
        }
        ViewerOpenRefusal::UnsupportedOption { option_name } => {
            format!("the receiving terminal cannot apply the open option {option_name}")
        }
        ViewerOpenRefusal::OpenFailed => {
            "the receiving terminal could not open the target".to_string()
        }
        ViewerOpenRefusal::SessionFolderUnavailable => {
            "the session folder is unavailable".to_string()
        }
        ViewerOpenRefusal::ForwardUnavailable => {
            "the forward needed to reach the terminal is unavailable".to_string()
        }
        ViewerOpenRefusal::InvalidPathNames => {
            "the path is not valid on the session machine".to_string()
        }
        ViewerOpenRefusal::InvalidUrl => {
            "the receiving terminal opens no such link; a file:// link opens with its path"
                .to_string()
        }
        ViewerOpenRefusal::DeclinedByViewer => {
            "the person at the receiving terminal denied the open".to_string()
        }
    }
}

/// Open every `targets` entry in order with the desktop opener of this machine.
///
/// # Errors
/// [`CliError::Runtime`] when the opener cannot start or exits unsuccessfully.
pub fn run_local_opener(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
) -> Result<(), CliError> {
    run_local_opener_with_path(targets, options, std::env::var_os("PATH").as_deref())
}

fn run_local_opener_with_path(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    path_entries: Option<&OsStr>,
) -> Result<(), CliError> {
    let system_options = SystemViewerOpenOptions {
        application_name: options.application_name.clone(),
        is_revealed: options.is_revealed,
        is_new_instance: options.is_new_instance,
        is_in_background: options.is_in_background,
    };
    if !targets.is_empty() {
        if let Some(option_name) = find_unsupported_viewer_open_option(&system_options) {
            return Err(CliError::Runtime {
                detail: format!("the local opener cannot apply the open option {option_name}"),
            });
        }
    }
    for target in targets {
        let system_target = match target {
            ViewerOpenTarget::Url { url } => SystemViewerTarget::Url(url.clone()),
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                SystemViewerTarget::Path(build_local_path(path_names)?)
            }
        };
        open_target_with_system_viewer(&system_target, &system_options, path_entries)
            .map_err(format_local_opener_error)?;
    }
    Ok(())
}

fn build_local_path(path_names: &[String]) -> Result<PathBuf, CliError> {
    if cfg!(windows) {
        let Some((drive_name, rest_names)) = path_names.split_first() else {
            return Err(CliError::Runtime {
                detail: "the path names no drive".to_string(),
            });
        };
        let mut path = PathBuf::from(format!("{drive_name}:\\"));
        for path_name in rest_names {
            path.push(path_name);
        }
        return Ok(path);
    }
    let mut path = PathBuf::from("/");
    for path_name in path_names {
        path.push(path_name);
    }
    Ok(path)
}

fn format_local_opener_error(open_error: SystemViewerOpenError) -> CliError {
    let detail = match open_error {
        SystemViewerOpenError::MissingOpener { tool_name } => {
            format!("{tool_name} was not found on PATH")
        }
        SystemViewerOpenError::OpenFailed { detail, .. } => detail,
    };
    CliError::Runtime { detail }
}

#[cfg(test)]
mod tests;
