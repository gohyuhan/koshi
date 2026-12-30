//! Check one received open request on the terminal that runs this client,
//! and open its targets.
//!
//! [`build_viewer_open_plan`] reads every target before anything opens. A URL
//! whose scheme is `http`, `https` or one of `open-url-schemes` opens with no
//! question. These ask the person first:
//!
//! - every other URL scheme, every file and every folder;
//! - a URL whose text can mislead about where it goes, and a `javascript`,
//!   `data` or `vbscript` URL ([`url_check`]);
//! - a request that names an application;
//! - a request whose `http` or `https` URL names a loopback port that this
//!   terminal does not forward;
//! - a request that would open more than
//!   [`UNASKED_OPEN_LIMIT`] targets in [`UNASKED_OPEN_WINDOW_DURATION`].
//!
//! A URL that [`url_check`] refuses opens nothing. [`open_on_viewer`] then
//! opens the targets in order.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use koshi_core::ids::PaneId;
use koshi_core::text::{decode_percent_escapes, format_visible_text};
use koshi_host::viewer_opener::{
    find_unsupported_viewer_open_option, open_target_with_system_viewer, SystemViewerOpenError,
    SystemViewerOpenOptions, SystemViewerTarget,
};
use koshi_ipc::forward_stream::find_loopback_url_port;
use koshi_ipc::protocol::{
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::ipc_client;
use koshi_link::remote_client::SavedServerHandle;
use koshi_link::router_client::submit_router_request;

mod url_check;

use url_check::check_url;

/// The targets a server opens on this terminal inside
/// [`UNASKED_OPEN_WINDOW_DURATION`] before the next one asks.
pub(crate) const UNASKED_OPEN_LIMIT: usize = 5;

/// How long an opened target counts toward [`UNASKED_OPEN_LIMIT`].
pub(crate) const UNASKED_OPEN_WINDOW_DURATION: Duration = Duration::from_secs(10);

/// What the plan of one open request reads about this terminal, beside the
/// request itself.
pub(crate) struct ViewerOpenSituation<'a> {
    /// The pane whose program asks.
    pub(crate) pane_id: PaneId,
    /// The saved server the terminal is attached to, such as `desk`, or `None`
    /// for a session on this machine.
    pub(crate) server_reference: Option<&'a str>,
    /// The URL schemes this viewer trusts (`open-url-schemes`).
    pub(crate) open_url_schemes: &'a [String],
    /// Whether this terminal forwards the loopback port it is given.
    pub(crate) is_port_forwarded: &'a dyn Fn(u16) -> bool,
    /// The targets this terminal opened inside
    /// [`UNASKED_OPEN_WINDOW_DURATION`], at most [`UNASKED_OPEN_LIMIT`].
    pub(crate) recent_open_count: usize,
}

/// What this terminal does with one open request before it opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewerOpenPlan {
    /// The question the person answers first, or `None` when the request
    /// opens with no question.
    pub(crate) open_question: Option<ViewerOpenQuestion>,
    /// The loopback ports this terminal forwards at the same number before it
    /// opens, ascending, each once. A plan that names one always asks.
    pub(crate) unforwarded_ports: Vec<u16>,
}

/// The question one open request asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewerOpenQuestion {
    /// The question's text:
    /// `pane …a1b2 on desk asks to open zoommtg://join?id=1`.
    pub(crate) question_text: String,
    /// The URL scheme that `Always` adds to `open-url-schemes`, or `None`
    /// when the question offers no `Always`.
    pub(crate) trusted_url_scheme: Option<String>,
}

/// The plan for the open request of `targets` with `options` in
/// `open_situation`:
///
/// - The module's list states what asks. Everything else opens with no
///   question.
/// - The loopback port of an `http` or `https` URL, and the loopback port of
///   every URL its query holds, such as an OAuth `redirect_uri`, are
///   forwarded after the person answers, before it opens. A port that this
///   terminal forwards already asks nothing.
/// - `Always` is offered when the one reason to ask is a scheme that
///   `open-url-schemes` does not list, and every URL that asks has it.
///
/// Example: `zoommtg://join?id=1` from a pane on `desk` asks
/// `pane …a1b2 on desk asks to open zoommtg://join?id=1` with `Always` for
/// `zoommtg`.
///
/// # Errors
/// The refusal of the first target that cannot open:
/// [`ViewerOpenRefusal::InvalidUrl`] for a URL that [`check_url`] refuses,
/// [`ViewerOpenRefusal::WrongTargetKind`] for a file or a folder
/// on a Windows viewer, which shows no session folder, and
/// [`ViewerOpenRefusal::UnsupportedOption`] when an open option cannot apply
/// on this platform.
pub(crate) fn build_viewer_open_plan(
    open_situation: &ViewerOpenSituation<'_>,
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
) -> Result<ViewerOpenPlan, ViewerOpenOutcome> {
    let mut untrusted_url_schemes: Vec<String> = Vec::new();
    let mut should_ask = options.application_name.is_some()
        || open_situation.recent_open_count + targets.len() > UNASKED_OPEN_LIMIT;
    let mut unforwarded_ports: Vec<u16> = Vec::new();
    let mut target_texts: Vec<String> = Vec::new();
    for target in targets {
        let (path_kind, path_names) = match target {
            ViewerOpenTarget::Url { url } => {
                let Some(checked_url) = check_url(url) else {
                    return Err(build_viewer_open_refusal_outcome(
                        target,
                        ViewerOpenRefusal::InvalidUrl,
                    ));
                };
                should_ask |= checked_url.should_ask;
                target_texts.push(checked_url.shown_text);
                let url_scheme = checked_url.url_scheme;
                if url_scheme == "http" || url_scheme == "https" {
                    unforwarded_ports.extend(list_loopback_url_ports(url));
                } else if !open_situation.open_url_schemes.contains(&url_scheme)
                    && !untrusted_url_schemes.contains(&url_scheme)
                {
                    untrusted_url_schemes.push(url_scheme);
                }
                continue;
            }
            ViewerOpenTarget::File { path_names } => ("file", path_names),
            ViewerOpenTarget::Folder { path_names } => ("folder", path_names),
        };
        if cfg!(windows) {
            return Err(build_viewer_open_refusal_outcome(
                target,
                ViewerOpenRefusal::WrongTargetKind,
            ));
        }
        should_ask = true;
        let path_owner = match open_situation.server_reference {
            Some(server_reference) => format!("{server_reference}'s"),
            None => "the".to_string(),
        };
        target_texts.push(format!(
            "{path_owner} {path_kind} {}",
            format_visible_text(&format!("/{}", path_names.join("/")))
        ));
    }
    unforwarded_ports.retain(|port| !(open_situation.is_port_forwarded)(*port));
    unforwarded_ports.sort_unstable();
    unforwarded_ports.dedup();
    should_ask |= !unforwarded_ports.is_empty();
    if let (Some(first_target), Some(option_name)) = (
        targets.first(),
        find_unsupported_viewer_open_option(&build_system_viewer_open_options(options)),
    ) {
        return Err(build_viewer_open_refusal_outcome(
            first_target,
            ViewerOpenRefusal::UnsupportedOption {
                option_name: option_name.to_string(),
            },
        ));
    }
    if targets.is_empty() || (!should_ask && untrusted_url_schemes.is_empty()) {
        return Ok(ViewerOpenPlan {
            open_question: None,
            unforwarded_ports,
        });
    }
    let trusted_url_scheme = match untrusted_url_schemes.as_slice() {
        [only_url_scheme] if !should_ask => Some(only_url_scheme.clone()),
        _ => None,
    };
    Ok(ViewerOpenPlan {
        open_question: Some(ViewerOpenQuestion {
            question_text: format_viewer_open_question_text(
                open_situation,
                &target_texts,
                &unforwarded_ports,
                options.application_name.as_deref(),
            ),
            trusted_url_scheme,
        }),
        unforwarded_ports,
    })
}

/// `options` as this platform's opener takes them.
fn build_system_viewer_open_options(options: &ViewerOpenOptions) -> SystemViewerOpenOptions {
    SystemViewerOpenOptions {
        application_name: options.application_name.clone(),
        is_revealed: options.is_revealed,
        is_new_instance: options.is_new_instance,
        is_in_background: options.is_in_background,
    }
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

/// The text of the question about an open request in `open_situation`: who
/// asks, each of `target_texts`, the application, the ports to forward, and
/// the count when the request passes [`UNASKED_OPEN_LIMIT`].
///
/// - `pane …a1b2 on desk asks to open https://example.com, desk's file
///   /home/user/run.sh`
/// - `pane …a1b2 on desk asks to open http://localhost:5173/ and forward
///   localhost port 5173 on this machine`
/// - `pane …a1b2 on desk asks to open https://example.com. That makes more
///   than 5 in 10 seconds`
fn format_viewer_open_question_text(
    open_situation: &ViewerOpenSituation<'_>,
    target_texts: &[String],
    unforwarded_ports: &[u16],
    application_name: Option<&str>,
) -> String {
    let mut question_text = open_situation.pane_id.format_short_label();
    if let Some(server_reference) = open_situation.server_reference {
        question_text.push_str(&format!(" on {server_reference}"));
    }
    question_text.push_str(&format!(" asks to open {}", target_texts.join(", ")));
    if let Some(application_name) = application_name {
        question_text.push_str(&format!(" in {}", format_visible_text(application_name)));
    }
    if !unforwarded_ports.is_empty() {
        let port_texts: Vec<String> = unforwarded_ports.iter().map(u16::to_string).collect();
        let port_word = if unforwarded_ports.len() == 1 {
            "port"
        } else {
            "ports"
        };
        question_text.push_str(&format!(
            " and forward localhost {port_word} {} on this machine",
            port_texts.join(", ")
        ));
    }
    if open_situation.recent_open_count + target_texts.len() > UNASKED_OPEN_LIMIT {
        question_text.push_str(&format!(
            ". That makes more than {UNASKED_OPEN_LIMIT} in {} seconds",
            UNASKED_OPEN_WINDOW_DURATION.as_secs()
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
    let system_options = build_system_viewer_open_options(options);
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
