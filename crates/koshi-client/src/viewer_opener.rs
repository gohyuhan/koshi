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
//! A target that the person clicked ([`ClickedTargetFacts`]) takes the same
//! checks. Its file or folder gets no question here while the text on the
//! screen names it. Its URL asks also while the text on the screen does not
//! name it.
//!
//! A URL that [`url_check`] refuses opens nothing. [`open_on_viewer`] then
//! reads each file and folder on this terminal, links followed. While one of
//! them can run a program and the person has not approved it, it opens
//! nothing ([`ViewerOpenAttempt::NeedsProgramConsent`]). Otherwise it opens
//! the targets in order.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use koshi_core::ids::PaneId;
use koshi_core::text::{decode_percent_escapes, format_visible_text, is_hidden_character};
use koshi_host::viewer_opener::{
    find_unsupported_viewer_open_option, open_target_with_system_viewer, SystemViewerOpenError,
    SystemViewerOpenOptions, SystemViewerTarget,
};
use koshi_ipc::forward_stream::find_loopback_url_port;
use koshi_ipc::protocol::{
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_ipc::transfer::OsFamily;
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

/// The ends of a name, after its last `.`, that a desktop runs, mounts or
/// installs when it opens it, or reads as a pointer to something else.
const PROGRAM_EXTENSIONS: [&str; 173] = [
    "accda",
    "accdb",
    "accde",
    "accdr",
    "action",
    "ade",
    "adp",
    "app",
    "appimage",
    "appinstaller",
    "applescript",
    "application",
    "appref-ms",
    "appx",
    "appxbundle",
    "as",
    "atloc",
    "bas",
    "bat",
    "bgi",
    "caction",
    "cdr",
    "cer",
    "chm",
    "cmd",
    "com",
    "command",
    "configprofile",
    "cpgz",
    "cpl",
    "crt",
    "dart",
    "dc42",
    "deb",
    "definition",
    "der",
    "desktop",
    "diagcab",
    "diagcfg",
    "diagpkg",
    "diskcopy42",
    "dmg",
    "dmgpart",
    "dvdr",
    "exe",
    "fileloc",
    "flatpakref",
    "flatpakrepo",
    "ftploc",
    "fxp",
    "gadget",
    "grp",
    "hlp",
    "hta",
    "img",
    "imgpart",
    "inetloc",
    "inf",
    "ins",
    "internetconnect",
    "inx",
    "iqy",
    "iso",
    "isp",
    "isu",
    "jar",
    "jnlp",
    "job",
    "library-ms",
    "lnk",
    "mad",
    "maf",
    "mag",
    "mam",
    "maq",
    "mar",
    "mas",
    "mat",
    "mau",
    "mav",
    "maw",
    "mda",
    "mdb",
    "mde",
    "mdt",
    "mdw",
    "mdz",
    "mmc",
    "mobileconfig",
    "mof",
    "mpkg",
    "msc",
    "msh",
    "msh1",
    "msh1xml",
    "msh2",
    "msh2xml",
    "mshxml",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "msu",
    "ndif",
    "networkconnect",
    "osas",
    "osax",
    "oxt",
    "paf",
    "pax",
    "pcd",
    "pet",
    "pif",
    "pkg",
    "plg",
    "prefpane",
    "prf",
    "prg",
    "ps1",
    "ps1xml",
    "ps2",
    "ps2xml",
    "psc1",
    "psc2",
    "psm1",
    "pup",
    "reg",
    "rgs",
    "rpm",
    "saver",
    "scf",
    "scpt",
    "scptd",
    "scr",
    "sct",
    "search-ms",
    "searchconnector-ms",
    "seplugin",
    "service",
    "settingcontent-ms",
    "shb",
    "shs",
    "slk",
    "slp",
    "smi",
    "snap",
    "sparsebundle",
    "sparseimage",
    "terminal",
    "toast",
    "tool",
    "u3p",
    "udif",
    "url",
    "vb",
    "vbe",
    "vbs",
    "vbscript",
    "vhd",
    "vhdx",
    "vsmacros",
    "webloc",
    "website",
    "wflow",
    "workflow",
    "ws",
    "wsc",
    "xbap",
    "xip",
    "xll",
    "xnk",
    "xrm-ms",
];

/// The ends of names that Windows runs and other systems open in an editor.
const WINDOWS_PROGRAM_EXTENSIONS: [&str; 17] = [
    "bash", "csh", "js", "jse", "ksh", "pl", "py", "pyc", "pyo", "pyw", "pyz", "pyzw", "rb", "sh",
    "tcsh", "wsf", "wsh",
];

/// Whether `file_name` ends in one of [`PROGRAM_EXTENSIONS`], in any case, or on
/// Windows in one of [`WINDOWS_PROGRAM_EXTENSIONS`].
fn is_program_name(file_name: &str) -> bool {
    let Some((_, extension)) = file_name.rsplit_once('.') else {
        return false;
    };
    let extension = extension.to_ascii_lowercase();
    PROGRAM_EXTENSIONS.contains(&extension.as_str())
        || (cfg!(windows) && WINDOWS_PROGRAM_EXTENSIONS.contains(&extension.as_str()))
}

/// What this terminal knows about a target that the person clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClickedTargetFacts {
    /// The saved server of the session, such as `desk`.
    pub(crate) server_reference: String,
    /// Whether the text that this terminal showed at the click names the
    /// target.
    pub(crate) is_named_on_screen: bool,
    /// The path of a file or folder target on the session machine, such as
    /// `/home/user/run.sh`, or `None` for a URL.
    pub(crate) session_path: Option<String>,
    /// The system the session runs on, which says how `session_path` reads.
    pub(crate) session_os_family: OsFamily,
}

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
    /// What is known about the one target when the person clicked it, or
    /// `None` for a request of a pane's program.
    pub(crate) clicked_target: Option<&'a ClickedTargetFacts>,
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
    /// Why the request asks.
    pub(crate) ask_reason: ViewerOpenAskReason,
}

/// Why one open request asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViewerOpenAskReason {
    /// A URL scheme that `open-url-schemes` does not list is the one reason,
    /// and `Always` adds it there.
    UntrustedUrlScheme(String),
    /// Loopback ports that this terminal does not forward yet are the one
    /// reason.
    UnforwardedPorts,
    /// Any other reason, or more than one.
    Other,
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
/// [`ViewerOpenRefusal::WrongTargetKind`] for a file or a folder on a Windows
/// viewer, which shows no session folder, and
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
    let is_named_on_screen = open_situation
        .clicked_target
        .is_none_or(|clicked_target| clicked_target.is_named_on_screen);
    let mut has_hidden_character = false;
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
                should_ask |= checked_url.should_ask || !is_named_on_screen;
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
        match open_situation.clicked_target {
            None => should_ask = true,
            Some(_) => {
                has_hidden_character = path_names
                    .iter()
                    .any(|path_name| path_name.chars().any(is_hidden_character));
                should_ask |= !is_named_on_screen || has_hidden_character;
            }
        }
        target_texts.push(format_path_target_text(
            open_situation.server_reference,
            path_kind,
            path_names,
        ));
    }
    unforwarded_ports.retain(|port| !(open_situation.is_port_forwarded)(*port));
    unforwarded_ports.sort_unstable();
    unforwarded_ports.dedup();
    let should_ask_without_ports = should_ask;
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
    let ask_reason = match untrusted_url_schemes.as_slice() {
        [only_url_scheme] if !should_ask => {
            ViewerOpenAskReason::UntrustedUrlScheme(only_url_scheme.clone())
        }
        [] if !should_ask_without_ports => ViewerOpenAskReason::UnforwardedPorts,
        _ => ViewerOpenAskReason::Other,
    };
    let question_text = match (open_situation.clicked_target, targets.first()) {
        (Some(clicked_target), Some(target)) => format_clicked_question_text(
            open_situation,
            clicked_target,
            target,
            &target_texts.join(", "),
            has_hidden_character,
            &unforwarded_ports,
        ),
        _ => format_viewer_open_question_text(
            open_situation,
            &target_texts,
            &unforwarded_ports,
            options.application_name.as_deref(),
        ),
    };
    Ok(ViewerOpenPlan {
        open_question: Some(ViewerOpenQuestion {
            question_text,
            ask_reason,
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

/// A file or folder target as a question about a pane's request shows it, such
/// as `desk's file /home/user/run.sh`, or `the folder /home/user` with no
/// `server_reference`.
fn format_path_target_text(
    server_reference: Option<&str>,
    path_kind: &str,
    path_names: &[String],
) -> String {
    let path_owner = match server_reference {
        Some(server_reference) => format!("{server_reference}'s"),
        None => "the".to_string(),
    };
    format!(
        "{path_owner} {path_kind} {}",
        format_visible_text(&format!("/{}", path_names.join("/")))
    )
}

/// The name of a clicked file or folder as its question shows it, such as
/// `run.sh of desk`.
fn format_clicked_subject(server_reference: &str, path_names: &[String]) -> String {
    let name = path_names.last().map_or("/", String::as_str);
    format_visible_text(&format!("{name} of {server_reference}"))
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
        question_text.push_str(&format!(
            " and forward localhost {} on this machine",
            format_port_words(unforwarded_ports)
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

/// `port 5173`, or `ports 3000, 5173`.
fn format_port_words(ports: &[u16]) -> String {
    let port_texts: Vec<String> = ports.iter().map(u16::to_string).collect();
    let port_word = if ports.len() == 1 { "port" } else { "ports" };
    format!("{port_word} {}", port_texts.join(", "))
}

/// The text of the question about `target`, which the person clicked and which
/// a question shows as `target_text`.
///
/// - `Open run.sh of desk? The text you clicked may name another file. The file
///   is /home/user/run.sh`
/// - `Open http://localhost:5173? This forwards localhost port 5173 on this
///   machine.`
fn format_clicked_question_text(
    open_situation: &ViewerOpenSituation<'_>,
    clicked_target: &ClickedTargetFacts,
    target: &ViewerOpenTarget,
    target_text: &str,
    has_hidden_character: bool,
    unforwarded_ports: &[u16],
) -> String {
    let (kind, subject) = match target {
        ViewerOpenTarget::Url { .. } => ("address", target_text.to_string()),
        ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
            let kind = if matches!(target, ViewerOpenTarget::File { .. }) {
                "file"
            } else {
                "folder"
            };
            (
                kind,
                format_clicked_subject(&clicked_target.server_reference, path_names),
            )
        }
    };
    let mut question_text = format!("Open {subject}?");
    if !clicked_target.is_named_on_screen {
        question_text.push_str(&format!(" The text you clicked may name another {kind}."));
    }
    if has_hidden_character {
        question_text.push_str(" Its path holds a hidden character.");
    }
    if !unforwarded_ports.is_empty() {
        question_text.push_str(&format!(
            " This forwards localhost {} on this machine.",
            format_port_words(unforwarded_ports)
        ));
    }
    if open_situation.recent_open_count >= UNASKED_OPEN_LIMIT {
        question_text.push_str(&format!(
            " That makes more than {UNASKED_OPEN_LIMIT} in {} seconds.",
            UNASKED_OPEN_WINDOW_DURATION.as_secs()
        ));
    }
    if let Some(session_path) = &clicked_target.session_path {
        question_text.push_str(&format!(
            " The {kind} is {}",
            format_visible_text(session_path)
        ));
    }
    question_text
}

/// A file or folder that can run a program, which the person has not approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProgramTarget {
    /// The target as the request names it, a file or a folder.
    pub(crate) target: ViewerOpenTarget,
    /// The path on this terminal that the target leads to, links followed. An
    /// approval of this target names this path.
    pub(crate) real_path: PathBuf,
}

/// What one call of [`open_on_viewer`] ended with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViewerOpenAttempt {
    /// The targets opened, or one was refused.
    Finished(ViewerOpenOutcome),
    /// Nothing opened. Each of these can run a program and is not approved.
    NeedsProgramConsent(Vec<ProgramTarget>),
}

/// The text of the question about `programs`, the targets of a request from
/// `pane_id` that can run a program. `clicked_target` is what the person
/// clicked, or `None` for a request of a pane's program.
///
/// - `Open run of desk? Opening it can run a program. The file is
///   /home/user/run`
/// - `pane …a1b2 on desk asks to open desk's file /home/user/notes. Opening it
///   can run a program. It leads to /home/user/setup.command`
///
/// `It leads to` names the real path of each target whose real name differs
/// from the name of the target.
pub(crate) fn format_program_question_text(
    pane_id: PaneId,
    server_reference: Option<&str>,
    clicked_target: Option<&ClickedTargetFacts>,
    programs: &[ProgramTarget],
) -> String {
    let mut target_texts = Vec::new();
    let mut link_texts = String::new();
    let mut clicked_kind = "file";
    for program in programs {
        let (path_kind, path_names) = match &program.target {
            ViewerOpenTarget::File { path_names } => ("file", path_names),
            ViewerOpenTarget::Folder { path_names } => ("folder", path_names),
            ViewerOpenTarget::Url { .. } => continue,
        };
        clicked_kind = path_kind;
        target_texts.push(match clicked_target {
            None => format_path_target_text(server_reference, path_kind, path_names),
            Some(clicked_target) => {
                format_clicked_subject(&clicked_target.server_reference, path_names)
            }
        });
        let real_name = program.real_path.file_name().map(OsStr::to_string_lossy);
        if real_name.as_deref() != path_names.last().map(String::as_str) {
            link_texts.push_str(&format!(
                " It leads to {}",
                format_visible_text(&program.real_path.to_string_lossy())
            ));
        }
    }
    let target_texts = target_texts.join(", ");
    match clicked_target {
        None => {
            let server_text = server_reference
                .map(|server_reference| format!(" on {server_reference}"))
                .unwrap_or_default();
            format!(
                "{}{server_text} asks to open {target_texts}. Opening it can run a program.\
                 {link_texts}",
                pane_id.format_short_label()
            )
        }
        Some(clicked_target) => {
            let session_path_text = clicked_target
                .session_path
                .as_deref()
                .map(|session_path| {
                    format!(
                        " The {clicked_kind} is {}",
                        format_visible_text(session_path)
                    )
                })
                .unwrap_or_default();
            format!(
                "Open {target_texts}? Opening it can run a program.{link_texts}{session_path_text}"
            )
        }
    }
}

/// Open `targets` in order on this terminal.
///
/// A file or folder target resolves under the session-folder mount of the saved
/// server `saved_server_handle` follows. With no `saved_server_handle` it is
/// refused with [`ViewerOpenRefusal::SessionFolderUnavailable`].
///
/// Unless `options` reveals it, each file and folder is read on this terminal
/// first, links followed. It can run a program when its name or the name it
/// leads to passes [`is_program_name`], or, on Unix, when it leads to a file
/// with an execute bit outside the session-folder mount. When one can and `approved_program_paths` does not hold
/// its real path, nothing opens. One that cannot be read is refused with
/// [`ViewerOpenRefusal::OpenFailed`]. Outside Windows the real path is the one
/// that opens.
#[must_use]
pub(crate) fn open_on_viewer(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    saved_server_handle: Option<&SavedServerHandle>,
    approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    open_on_viewer_with_path(
        targets,
        options,
        saved_server_handle,
        approved_program_paths,
        std::env::var_os("PATH").as_deref(),
        &resolve_viewer_session_folder_mount_path,
    )
}

fn open_on_viewer_with_path(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    saved_server_handle: Option<&SavedServerHandle>,
    approved_program_paths: &[PathBuf],
    path_entries: Option<&OsStr>,
    resolve_mount_path: &dyn Fn(&SavedServerHandle) -> Result<PathBuf, ViewerOpenRefusal>,
) -> ViewerOpenAttempt {
    let system_options = build_system_viewer_open_options(options);
    if let Some(first_target) = targets.first() {
        if let Some(option_name) = find_unsupported_viewer_open_option(&system_options) {
            return ViewerOpenAttempt::Finished(build_viewer_open_refusal_outcome(
                first_target,
                ViewerOpenRefusal::UnsupportedOption {
                    option_name: option_name.to_string(),
                },
            ));
        }
    }
    let mut resolved_mount_path: Option<PathBuf> = None;
    let mut prepared_targets = Vec::with_capacity(targets.len());
    let mut unapproved_programs = Vec::new();
    for target in targets {
        let prepared_target = match target {
            ViewerOpenTarget::Url { url } => Ok(SystemViewerTarget::Url(url.clone())),
            ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
                let named_path = match saved_server_handle {
                    None => Err(ViewerOpenRefusal::SessionFolderUnavailable),
                    Some(saved_server_handle) => match &resolved_mount_path {
                        Some(mount_path) => Ok(build_viewer_path(mount_path, path_names)),
                        None => resolve_mount_path(saved_server_handle)
                            .and_then(|mount_path| {
                                fs::canonicalize(mount_path)
                                    .map_err(|_| ViewerOpenRefusal::SessionFolderUnavailable)
                            })
                            .map(|mount_path| {
                                build_viewer_path(
                                    resolved_mount_path.insert(mount_path),
                                    path_names,
                                )
                            }),
                    },
                };
                named_path.and_then(|named_path| {
                    if options.is_revealed {
                        return Ok(SystemViewerTarget::Path(named_path));
                    }
                    let inspected_path = inspect_path_to_open(
                        &named_path,
                        resolved_mount_path.as_deref(),
                    )
                    .map_err(|read_error| {
                        tracing::warn!(%read_error, "could not read a target before opening it");
                        ViewerOpenRefusal::OpenFailed
                    })?;
                    if inspected_path.can_run_a_program
                        && !approved_program_paths.contains(&inspected_path.real_path)
                    {
                        unapproved_programs.push(ProgramTarget {
                            target: target.clone(),
                            real_path: inspected_path.real_path.clone(),
                        });
                    }
                    // ShellExecuteW takes no `\\?\` path, which the real path is.
                    Ok(SystemViewerTarget::Path(if cfg!(windows) {
                        named_path
                    } else {
                        inspected_path.real_path
                    }))
                })
            }
        };
        let is_refused = prepared_target.is_err();
        prepared_targets.push((target, prepared_target));
        if is_refused {
            break;
        }
    }
    if !unapproved_programs.is_empty() {
        return ViewerOpenAttempt::NeedsProgramConsent(unapproved_programs);
    }
    for (target, prepared_target) in prepared_targets {
        let system_target = match prepared_target {
            Ok(system_target) => system_target,
            Err(refusal) => {
                return ViewerOpenAttempt::Finished(build_viewer_open_refusal_outcome(
                    target, refusal,
                ))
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
            return ViewerOpenAttempt::Finished(build_viewer_open_refusal_outcome(target, refusal));
        }
    }
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

/// What this terminal reads about one path before it opens it.
struct InspectedPath {
    /// The path with every link followed.
    real_path: PathBuf,
    /// Whether opening it can run a program.
    can_run_a_program: bool,
}

/// Read what `named_path` leads to. An execute bit counts for a file outside
/// `session_folder_path`, the mount that runs no program, given with every link
/// followed.
///
/// # Errors
/// The read error when a link does not resolve or the metadata cannot be read.
fn inspect_path_to_open(
    named_path: &Path,
    session_folder_path: Option<&Path>,
) -> io::Result<InspectedPath> {
    let real_path = fs::canonicalize(named_path)?;
    let metadata = fs::metadata(&real_path)?;
    let can_run_a_program = [named_path, &real_path].iter().any(|path| {
        path.file_name()
            .is_some_and(|file_name| is_program_name(&file_name.to_string_lossy()))
    }) || (has_execute_bit(&metadata)
        && !session_folder_path.is_some_and(|folder_path| real_path.starts_with(folder_path)));
    Ok(InspectedPath {
        real_path,
        can_run_a_program,
    })
}

/// Whether `metadata` is of a file with an execute bit.
#[cfg(unix)]
fn has_execute_bit(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

/// Whether `metadata` is of a file with an execute bit, which only Unix files
/// have.
#[cfg(not(unix))]
fn has_execute_bit(_metadata: &fs::Metadata) -> bool {
    false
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
        RouterResult::SessionFolderOpened { mount_path, .. } => Ok(mount_path),
        _ => Err(ViewerOpenRefusal::SessionFolderUnavailable),
    }
}

#[cfg(test)]
mod tests;
