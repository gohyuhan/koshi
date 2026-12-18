//! Check one received open request on the terminal that runs this client,
//! and open its targets.
//!
//! [`build_viewer_open_plan`] reads every target before anything opens: a URL
//! whose scheme is `http`, `https` or one of `open-url-schemes` opens with no
//! question; every other URL scheme, every file and folder, and every request
//! that names an application asks the person first. A text with no URL scheme
//! and a `file` URL are refused. [`open_on_viewer`] then opens the targets in
//! order.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use koshi_core::text::{decode_percent_escapes, sanitize_reported_text};
use koshi_host::viewer_opener::{
    open_target_with_system_viewer, SystemViewerOpenError, SystemViewerOpenOptions,
    SystemViewerTarget,
};
use koshi_ipc::forward_stream::find_loopback_url_port;
use koshi_ipc::protocol::{
    find_url_scheme, ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::ipc_client;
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
/// - A URL whose scheme is `http` or `https` opens with no question. Its
///   loopback port, and the loopback port of every URL its query holds, such
///   as an OAuth `redirect_uri`, are forwarded first.
/// - A URL whose scheme `open_url_schemes` lists opens with no question.
/// - A URL of any other scheme, a file, a folder, and any request that names
///   an application ask.
/// - `Always` is offered when every target that asks is a URL of one scheme
///   and the request names no application.
///
/// Example: `zoommtg://join?id=1` from `work` asks
/// `work asks to open zoommtg://join?id=1` with `Always` for `zoommtg`.
///
/// # Errors
/// The refusal of the first target that cannot open:
/// [`ViewerOpenRefusal::InvalidUrl`] for a URL with no scheme or the `file`
/// scheme, and [`ViewerOpenRefusal::WrongTargetKind`] for a file or a folder
/// on a Windows viewer, which shows no session folder.
pub fn build_viewer_open_plan(
    session_name: &str,
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    open_url_schemes: &[String],
) -> Result<ViewerOpenPlan, ViewerOpenOutcome> {
    let mut first_asking_target: Option<&ViewerOpenTarget> = None;
    let mut asking_url_schemes: Vec<String> = Vec::new();
    let mut has_asking_path = false;
    let mut loopback_ports: Vec<u16> = Vec::new();
    for target in targets {
        match target {
            ViewerOpenTarget::Url { url } => {
                let Some(url_scheme) = find_url_scheme(url) else {
                    return Err(refusal_outcome(target, ViewerOpenRefusal::InvalidUrl));
                };
                let url_scheme = url_scheme.to_ascii_lowercase();
                match url_scheme.as_str() {
                    "file" => {
                        return Err(refusal_outcome(target, ViewerOpenRefusal::InvalidUrl));
                    }
                    "http" | "https" => loopback_ports.extend(list_loopback_url_ports(url)),
                    _ if open_url_schemes.contains(&url_scheme) => {}
                    _ => {
                        first_asking_target.get_or_insert(target);
                        if !asking_url_schemes.contains(&url_scheme) {
                            asking_url_schemes.push(url_scheme);
                        }
                    }
                }
            }
            ViewerOpenTarget::File { .. } | ViewerOpenTarget::Folder { .. } => {
                if cfg!(windows) {
                    return Err(refusal_outcome(target, ViewerOpenRefusal::WrongTargetKind));
                }
                first_asking_target.get_or_insert(target);
                has_asking_path = true;
            }
        }
    }
    loopback_ports.sort_unstable();
    loopback_ports.dedup();
    let application_name = options.application_name.as_deref();
    let question_target = match (first_asking_target, application_name, targets.first()) {
        (Some(asking_target), _, _) => asking_target,
        (None, Some(_), Some(first_target)) => first_target,
        (None, _, _) => {
            return Ok(ViewerOpenPlan {
                open_question: None,
                loopback_ports,
            })
        }
    };
    let trusted_url_scheme = match asking_url_schemes.as_slice() {
        [only_url_scheme] if !has_asking_path && application_name.is_none() => {
            Some(only_url_scheme.clone())
        }
        _ => None,
    };
    Ok(ViewerOpenPlan {
        open_question: Some(ViewerOpenQuestion {
            question_text: format_viewer_open_question_text(
                session_name,
                question_target,
                targets.len(),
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
        if let Some(loopback_port) =
            decode_percent_escapes(query_value).and_then(|value| find_loopback_url_port(&value))
        {
            loopback_ports.push(loopback_port);
        }
    }
    loopback_ports
}

/// The text of the question about an open request of `target_count`
/// targets from the session `session_name`: `question_target` names the
/// first target that asks, the other targets count as `and <n> more`, and
/// `application_name` follows as `in <application>`. Each part from the
/// session is sanitized ([`sanitize_reported_text`]).
///
/// Example: `work asks to open /home/user/tmp/run.sh and 1 more in Terminal`.
fn format_viewer_open_question_text(
    session_name: &str,
    question_target: &ViewerOpenTarget,
    target_count: usize,
    application_name: Option<&str>,
) -> String {
    let target_text = match question_target {
        ViewerOpenTarget::Url { url } => sanitize_reported_text(url),
        ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
            sanitize_reported_text(&format!("/{}", path_names.join("/")))
        }
    };
    let mut question_text = format!("{session_name} asks to open {target_text}");
    if target_count > 1 {
        question_text.push_str(&format!(" and {} more", target_count - 1));
    }
    if let Some(application_name) = application_name {
        question_text.push_str(&format!(" in {}", sanitize_reported_text(application_name)));
    }
    question_text
}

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
