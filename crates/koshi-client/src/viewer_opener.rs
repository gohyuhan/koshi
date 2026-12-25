//! Check one received open request on the terminal that runs this client,
//! and open its targets.
//!
//! [`build_viewer_open_plan`] reads every target before anything opens: a URL
//! whose scheme is `http`, `https` or one of `open-url-schemes` opens with no
//! question, unless an `http` or `https` URL names a loopback port to
//! forward; every other URL scheme, every file and folder, every request that
//! names an application, and every request that forwards a loopback port asks
//! the person first. A text with no URL scheme and a `file` URL are refused.
//! [`open_on_viewer`] then opens the targets in order.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use koshi_core::text::{decode_percent_escapes, sanitize_reported_text};
use koshi_host::viewer_opener::{
    find_unsupported_viewer_open_option, open_target_with_system_viewer, SystemViewerOpenError,
    SystemViewerOpenOptions, SystemViewerTarget,
};
use koshi_ipc::forward_stream::find_loopback_url_port;
use koshi_ipc::protocol::{
    find_url_scheme, ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::ipc_client;
use koshi_link::remote_client::SavedServerHandle;
use koshi_link::router_client::submit_router_request;

/// What this terminal does with one open request before it opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerOpenPlan {
    /// The question the person answers first, or `None` when the request
    /// opens with no question.
    pub open_question: Option<ViewerOpenQuestion>,
    /// The loopback ports this terminal forwards at the same number before it
    /// opens, ascending, each once.
    pub loopback_ports: Vec<u16>,
}

/// The question one open request asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerOpenQuestion {
    /// The question's text: `work asks to open zoommtg://join?id=1`.
    pub question_text: String,
    /// The URL scheme that `Always` adds to `open-url-schemes`, or `None`
    /// when the question offers no `Always`.
    pub trusted_url_scheme: Option<String>,
}

/// The plan for the open request of `targets` with `options` from the
/// session `session_name`, with `open_url_schemes` the schemes this viewer
/// trusts:
///
/// - A URL whose scheme is `http` or `https` opens with no question unless
///   it names a loopback port to forward. Its loopback port, and the loopback
///   port of every URL its query holds, such as an OAuth `redirect_uri`, are
///   forwarded after the person answers, before it opens.
/// - A URL whose scheme `open_url_schemes` lists opens with no question.
/// - A URL of any other scheme, a file, a folder, and any request that names
///   an application ask.
/// - `Always` is offered when every target that asks is a URL of one scheme,
///   no application option is set, and there are no loopback ports to forward.
/// - Any target other than a URL scheme trusted above asks the person.
/// - An application option or loopback ports make the plan ask the person.
/// - An open option this platform's opener cannot apply is refused with
///   [`ViewerOpenRefusal::UnsupportedOption`].
///
/// Example: `zoommtg://join?id=1` from `work` asks
/// `work asks to open zoommtg://join?id=1` with `Always` for `zoommtg`.
///
/// # Errors
/// The refusal of the first target that cannot open:
/// [`ViewerOpenRefusal::InvalidUrl`] for a URL with no scheme or the `file`
/// scheme, [`ViewerOpenRefusal::WrongTargetKind`] for a file or a folder
/// on a Windows viewer, which shows no session folder, and
/// [`ViewerOpenRefusal::UnsupportedOption`] when an open option cannot apply
/// on this platform.
pub fn build_viewer_open_plan(
    session_name: &str,
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    open_url_schemes: &[String],
) -> Result<ViewerOpenPlan, ViewerOpenOutcome> {
    let mut has_asking_target = false;
    let mut asking_url_schemes: Vec<String> = Vec::new();
    let mut has_asking_path = false;
    let mut loopback_ports: Vec<u16> = Vec::new();
    for target in targets {
        match target {
            ViewerOpenTarget::Url { url } => {
                let Some(url_scheme) = find_url_scheme(url) else {
                    return Err(build_viewer_open_refusal_outcome(
                        target,
                        ViewerOpenRefusal::InvalidUrl,
                    ));
                };
                let url_scheme = url_scheme.to_ascii_lowercase();
                match url_scheme.as_str() {
                    "file" => {
                        return Err(build_viewer_open_refusal_outcome(
                            target,
                            ViewerOpenRefusal::InvalidUrl,
                        ));
                    }
                    "http" | "https" => loopback_ports.extend(list_loopback_url_ports(url)),
                    _ if open_url_schemes.contains(&url_scheme) => {}
                    _ => {
                        has_asking_target = true;
                        if !asking_url_schemes.contains(&url_scheme) {
                            asking_url_schemes.push(url_scheme);
                        }
                    }
                }
            }
            ViewerOpenTarget::File { .. } | ViewerOpenTarget::Folder { .. } => {
                if cfg!(windows) {
                    return Err(build_viewer_open_refusal_outcome(
                        target,
                        ViewerOpenRefusal::WrongTargetKind,
                    ));
                }
                has_asking_target = true;
                has_asking_path = true;
            }
        }
    }
    if targets.is_empty() {
        return Ok(ViewerOpenPlan {
            open_question: None,
            loopback_ports,
        });
    }
    loopback_ports.sort_unstable();
    loopback_ports.dedup();
    let application_name = options.application_name.as_deref();
    let system_options = SystemViewerOpenOptions {
        application_name: options.application_name.clone(),
        is_revealed: options.is_revealed,
        is_new_instance: options.is_new_instance,
        is_in_background: options.is_in_background,
    };
    if let Some(option_name) = find_unsupported_viewer_open_option(&system_options) {
        return Err(build_viewer_open_refusal_outcome(
            &targets[0],
            ViewerOpenRefusal::UnsupportedOption {
                option_name: option_name.to_string(),
            },
        ));
    }
    let is_question_needed =
        has_asking_target || application_name.is_some() || !loopback_ports.is_empty();
    if !is_question_needed {
        return Ok(ViewerOpenPlan {
            open_question: None,
            loopback_ports,
        });
    }
    let trusted_url_scheme = match asking_url_schemes.as_slice() {
        [only_url_scheme]
            if !has_asking_path && application_name.is_none() && loopback_ports.is_empty() =>
        {
            Some(only_url_scheme.clone())
        }
        _ => None,
    };
    Ok(ViewerOpenPlan {
        open_question: Some(ViewerOpenQuestion {
            question_text: format_viewer_open_question_text(
                session_name,
                targets,
                &loopback_ports,
                application_name,
            ),
            trusted_url_scheme,
        }),
        loopback_ports,
    })
}

/// The loopback ports `url` names ([`find_loopback_url_port`]): its own, and
/// the port of each loopback URL that a value of its query holds,
/// percent-decoded, in URL order.
///
/// Example: `https://example.com/login?redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2Fcb`
/// gives `8080`.
fn list_loopback_url_ports(url: &str) -> Vec<u16> {
    let mut loopback_ports: Vec<u16> = find_loopback_url_port(url).into_iter().collect();
    let Some((_, query_and_fragment)) = url.split_once('?') else {
        return loopback_ports;
    };
    let query = query_and_fragment
        .split_once('#')
        .map_or(query_and_fragment, |(query, _)| query);
    for query_pair in query.split('&') {
        let query_value = query_pair
            .split_once('=')
            .map_or(query_pair, |(_, query_value)| query_value);
        if let Some(loopback_port) = decode_percent_escapes(query_value)
            .and_then(|decoded_query_value| find_loopback_url_port(&decoded_query_value))
        {
            loopback_ports.push(loopback_port);
        }
    }
    loopback_ports
}

/// The text of the question about an open request of `targets` from the
/// session `session_name`: every target follows as a sanitized value, then
/// the application name and forwarded loopback ports. Every part from the
/// session is sanitized ([`sanitize_reported_text`]).
///
/// Example: `work asks to open https://example.com and /home/user/run.sh`
fn format_viewer_open_question_text(
    session_name: &str,
    targets: &[ViewerOpenTarget],
    loopback_ports: &[u16],
    application_name: Option<&str>,
) -> String {
    let target_texts: Vec<String> = targets
        .iter()
        .map(|target| match target {
            ViewerOpenTarget::Url { url } => sanitize_reported_text(url),
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                sanitize_reported_text(&format!("/{}", path_names.join("/")))
            }
        })
        .collect();
    let mut question_text = format!("{session_name} asks to open {}", target_texts.join(", "));
    if let Some(application_name) = application_name {
        question_text.push_str(&format!(" in {}", sanitize_reported_text(application_name)));
    }
    if !loopback_ports.is_empty() {
        let port_texts: Vec<String> = loopback_ports
            .iter()
            .map(|loopback_port| loopback_port.to_string())
            .collect();
        let port_word = if loopback_ports.len() == 1 {
            "port"
        } else {
            "ports"
        };
        question_text.push_str(&format!(
            " and forward localhost {port_word} {} on this machine",
            port_texts.join(", ")
        ));
    }
    question_text
}

/// Open `targets` in order on this terminal and return the outcome.
///
/// A file or folder target on Unix resolves under the session-folder mount of
/// the saved server `saved_server_handle` follows. A file or folder target with
/// no `saved_server_handle` is refused with
/// [`ViewerOpenRefusal::SessionFolderUnavailable`].
#[must_use]
pub fn open_on_viewer(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    saved_server_handle: Option<&SavedServerHandle>,
) -> ViewerOpenOutcome {
    open_on_viewer_with_path(
        targets,
        options,
        saved_server_handle,
        std::env::var_os("PATH").as_deref(),
        &resolve_viewer_session_folder_mount_path,
    )
}

fn open_on_viewer_with_path(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    saved_server_handle: Option<&SavedServerHandle>,
    path_entries: Option<&OsStr>,
    resolve_mount_path: &dyn Fn(&SavedServerHandle) -> Result<PathBuf, ViewerOpenRefusal>,
) -> ViewerOpenOutcome {
    let system_options = SystemViewerOpenOptions {
        application_name: options.application_name.clone(),
        is_revealed: options.is_revealed,
        is_new_instance: options.is_new_instance,
        is_in_background: options.is_in_background,
    };
    if let Some(first_target) = targets.first() {
        if let Some(option_name) = find_unsupported_viewer_open_option(&system_options) {
            return build_viewer_open_refusal_outcome(
                first_target,
                ViewerOpenRefusal::UnsupportedOption {
                    option_name: option_name.to_string(),
                },
            );
        }
    }
    let mut resolved_mount_path: Option<PathBuf> = None;
    for target in targets {
        let system_target = match target {
            ViewerOpenTarget::Url { url } => SystemViewerTarget::Url(url.clone()),
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                let mount_path = if let Some(mount_path) = &resolved_mount_path {
                    mount_path.clone()
                } else {
                    let Some(saved_server_handle) = saved_server_handle else {
                        return build_viewer_open_refusal_outcome(
                            target,
                            ViewerOpenRefusal::SessionFolderUnavailable,
                        );
                    };
                    match resolve_mount_path(saved_server_handle) {
                        Ok(mount_path) => {
                            resolved_mount_path = Some(mount_path.clone());
                            mount_path
                        }
                        Err(refusal) => return build_viewer_open_refusal_outcome(target, refusal),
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
                SystemViewerOpenError::OpenFailed { tool_name, detail } => {
                    tracing::warn!(tool_name, %detail, "viewer opener failed");
                    ViewerOpenRefusal::OpenFailed
                }
            };
            return build_viewer_open_refusal_outcome(target, refusal);
        }
    }
    ViewerOpenOutcome::Opened
}

fn build_viewer_open_refusal_outcome(
    target: &ViewerOpenTarget,
    refusal: ViewerOpenRefusal,
) -> ViewerOpenOutcome {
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
    saved_server_handle: &SavedServerHandle,
) -> Result<PathBuf, ViewerOpenRefusal> {
    let saved_server = saved_server_handle
        .refresh_saved_server()
        .map_err(|_| ViewerOpenRefusal::SessionFolderUnavailable)?;
    let runtime_directory = ipc_client::resolve_runtime_directory()
        .map_err(|_| ViewerOpenRefusal::SessionFolderUnavailable)?;
    let router_result = submit_router_request(
        &runtime_directory,
        RouterRequestKind::OpenSessionFolder {
            server_reference: saved_server.get_server_reference().to_string(),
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
