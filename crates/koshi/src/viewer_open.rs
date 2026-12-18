//! `koshi open`: check the targets, ask the pane's session to open them on the
//! pane's receiving terminal, and open them on this machine when the session
//! handles them locally.

use std::path::{Component, Path};
use std::process::Command;

use koshi_ipc::protocol::{
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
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
    match submit_in_session_open_on_viewer(
        &in_session_context,
        in_session_context.pane_id,
        client_id,
        targets,
        ViewerOpenOptions::default(),
    )? {
        ViewerOpenOutcome::Opened => Ok(()),
        ViewerOpenOutcome::Refused {
            refusal: ViewerOpenRefusal::HandledLocally,
            ..
        } => run_local_opener(target_arguments),
        ViewerOpenOutcome::Refused {
            failed_target,
            refusal,
        } => Err(CliError::Runtime {
            detail: format_viewer_open_refusal(&failed_target, &refusal),
        }),
    }
}

/// The [`ViewerOpenTarget`] for one command-line target: a URL, or the file
/// or folder at `target_argument` on this machine.
///
/// # Errors
/// The reason text when `target_argument` is not a URL and names no file or
/// folder, or is not valid UTF-8.
pub fn build_viewer_open_target(target_argument: &str) -> Result<ViewerOpenTarget, String> {
    if is_url(target_argument) {
        return Ok(ViewerOpenTarget::Url {
            url: target_argument.to_string(),
        });
    }
    let absolute_path = std::path::absolute(target_argument)
        .map_err(|io_error| format!("{target_argument} cannot be resolved: {io_error}"))?;
    let metadata = std::fs::metadata(&absolute_path).map_err(|metadata_error| {
        format!(
            "{} is not a file or a folder: {metadata_error}",
            absolute_path.display()
        )
    })?;
    let path_names = path_names_of(&absolute_path);
    let is_valid = path_names
        .first()
        .is_some_and(|path_name| is_valid_path_names_start(path_name));
    if !is_valid {
        return Err(format!(
            "{} is not a file or a folder",
            absolute_path.display()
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

/// Whether `target_argument` starts with a URL scheme: one ASCII letter
/// followed by zero or more ASCII letters, digits, `+`, `-` or `.`, then `:`.
/// A single-letter scheme is not a URL, so `C:\folder` is a path.
fn is_url(target_argument: &str) -> bool {
    let Some((scheme, _rest)) = target_argument.split_once(':') else {
        return false;
    };
    if scheme.len() < 2 {
        return false;
    }
    let mut scheme_characters = scheme.chars();
    scheme_characters
        .next()
        .is_some_and(|first_character| first_character.is_ascii_alphabetic())
        && scheme_characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
}

fn is_valid_path_names_start(path_name: &str) -> bool {
    if cfg!(windows) {
        path_name.len() == 1 && path_name.as_bytes()[0].is_ascii_alphabetic()
    } else {
        !path_name.is_empty()
    }
}

/// The root-relative path components of `path`, with `.` dropped and `..`
/// applied. A Windows drive prefix becomes its upper-case drive letter.
fn path_names_of(path: &Path) -> Vec<String> {
    let mut path_names: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_characters = drive_text.chars();
                if let (Some(drive_letter), Some(':')) =
                    (drive_text_characters.next(), drive_text_characters.next())
                {
                    if drive_text_characters.next().is_none() {
                        path_names.push(drive_letter.to_ascii_uppercase().to_string());
                    }
                }
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if !path_names.is_empty() {
                    path_names.pop();
                }
            }
            Component::Normal(name) => {
                path_names.push(name.to_string_lossy().into_owned());
            }
        }
    }
    path_names
}

/// The reason text for a refused open: `failed_target` and `refusal` describe
/// the outcome.
pub fn format_viewer_open_refusal(
    failed_target: &ViewerOpenTarget,
    refusal: &ViewerOpenRefusal,
) -> String {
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
            format!("{} is not a file or a folder", format_target(failed_target))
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
    }
}

/// The text of `target` for a message: the URL, or the absolute path.
fn format_target(target: &ViewerOpenTarget) -> String {
    match target {
        ViewerOpenTarget::Url { url } => url.clone(),
        ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
            if cfg!(windows) {
                let mut path_names = path_names.iter();
                let Some(root_name) = path_names.next() else {
                    return String::new();
                };
                let rest_text = path_names.cloned().collect::<Vec<_>>().join("\\");
                if rest_text.is_empty() {
                    format!("{root_name}:\\")
                } else {
                    format!("{root_name}:\\{rest_text}")
                }
            } else {
                format!("/{}", path_names.join("/"))
            }
        }
    }
}

/// Open `target_arguments` with the default opener of this machine.
///
/// # Errors
/// The failure text when the opener cannot start or exits with a non-zero
/// status.
pub fn run_local_opener(target_arguments: &[String]) -> Result<(), CliError> {
    let failure_detail = |detail: String| CliError::Runtime { detail };
    if cfg!(target_os = "macos") {
        let status = Command::new("open")
            .args(target_arguments)
            .status()
            .map_err(|open_error| failure_detail(format!("open failed: {open_error}")))?;
        if !status.success() {
            return Err(failure_detail("open failed".to_string()));
        }
        return Ok(());
    }
    if cfg!(windows) {
        for target_argument in target_arguments {
            let status = Command::new("cmd")
                .arg("/C")
                .arg("start")
                .arg("")
                .arg(target_argument)
                .status()
                .map_err(|open_error| failure_detail(format!("start failed: {open_error}")))?;
            if !status.success() {
                return Err(failure_detail("start failed".to_string()));
            }
        }
        return Ok(());
    }
    for target_argument in target_arguments {
        let status = Command::new("xdg-open")
            .arg(target_argument)
            .status()
            .map_err(|open_error| failure_detail(format!("xdg-open failed: {open_error}")))?;
        if !status.success() {
            return Err(failure_detail("xdg-open failed".to_string()));
        }
    }
    Ok(())
}
