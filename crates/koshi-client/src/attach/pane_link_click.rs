//! A Ctrl+click on a link, a file or a folder of a pane, from the press to the
//! target that this terminal opens.
//!
//! 1. A left press with Ctrl and no other modifier on the content of the
//!    focused pane sends one `FindPaneLink` for the pressed cell. The mouse
//!    actions that this press and the events after it decide stay in the pile.
//! 2. An answer that names a URI, a file or a folder drops the pile and gives
//!    the target to open ([`ClickedTarget`]). The program in the pane gets
//!    nothing of the click.
//! 3. Any other answer sends the pile, and the program gets the click. An answer
//!    that the path names nothing also posts one line, while the program takes
//!    no mouse input.
//! 4. A key press, a paste, another press, a wheel tick, or the pointer leaving
//!    the pressed cell with the button held sends the pile first. So do
//!    [`LINK_ANSWER_WAIT_DURATION`] with no answer and a `Resync`. An answer
//!    that arrives after that changes nothing. Another press with Ctrl then asks
//!    the session by itself.
//!
//! Only a terminal attached from another machine with a grant for the whole
//! session machine looks a click up.
//!
//! Example: a pane of `desk` shows `src/main.rs:42: error`. A Ctrl+click on it
//! opens `src/main.rs` of `desk` in the app that this machine opens it with.

use std::num::NonZeroU32;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::command::GridPosition;
use koshi_core::geometry::Point;
use koshi_core::ids::PaneId;
use koshi_core::key::KeyEventKind;
use koshi_core::mouse::{MouseInput, MouseKind};
use koshi_core::notification::NotificationSeverity;
use koshi_core::text::{find_drive_path_in_url_path, parse_file_url, sanitize_reported_text};
use koshi_ipc::protocol::{
    IpcRequestKind, PaneLink, SessionPathKind, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_ipc::transfer::OsFamily;
use koshi_runtime::runtime::event::RuntimeEvent;

use self::clicked_text::ClickedText;
use super::Uplink;
use crate::paste_classifier::{format_quoted_path, WordQuoting};
use crate::viewer_opener::ClickedTargetFacts;
use crate::Client;

pub(super) mod clicked_text;

/// The longest time a click waits for the session's answer.
const LINK_ANSWER_WAIT_DURATION: Duration = Duration::from_secs(5);

/// The Ctrl+click whose `FindPaneLink` has no answer yet.
#[derive(Debug, Clone)]
pub(super) struct WaitingLinkClick {
    /// The `request_id` of the `FindPaneLink`.
    request_id: u64,
    /// The screen cell of the press.
    pressed_position: Point,
    /// The text that this terminal showed at the press, or `None` when it
    /// showed no text there.
    clicked_text: Option<ClickedText>,
    /// Whether the pane's program takes mouse input.
    is_mouse_reported: bool,
    /// The clicked pane.
    pane_id: PaneId,
    /// When the wait ends with no answer.
    gives_up_at: Instant,
}

/// What a person clicked, as this terminal opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClickedTarget {
    /// The clicked pane.
    pub(super) pane_id: PaneId,
    /// The URL, the file or the folder.
    pub(super) open_target: ViewerOpenTarget,
    /// What this terminal knows about it.
    pub(super) facts: ClickedTargetFacts,
}

/// What the answer to a click asks of this terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClickAnswer {
    /// Open the target. The program in the pane gets nothing of the click.
    Open(ClickedTarget),
    /// The clicked path, as printed, names nothing on the session's machine,
    /// and the program takes no mouse input.
    NothingThere(String),
}

impl Uplink {
    /// Ask the session for the link at `grid_position` in `pane_id`, and make the
    /// press on the screen cell `pressed_position` the click that waits for the
    /// answer. `clicked_text` is the text that this terminal shows there, and
    /// `is_mouse_reported` says that the pane's program takes mouse input.
    pub(super) fn send_link_click(
        &mut self,
        pane_id: PaneId,
        grid_position: GridPosition,
        clicked_text: Option<ClickedText>,
        is_mouse_reported: bool,
        pressed_position: Point,
        current_time: Instant,
    ) {
        let request_id = self.send_request(IpcRequestKind::FindPaneLink {
            pane_id,
            line_index: grid_position.row_index,
            column_index: grid_position.column_index,
        });
        self.waiting_link_click = Some(WaitingLinkClick {
            request_id,
            pressed_position,
            clicked_text,
            is_mouse_reported,
            pane_id,
            gives_up_at: current_time + LINK_ANSWER_WAIT_DURATION,
        });
    }

    /// Whether a click waits and `mouse_input` ends the wait: a press, a wheel
    /// tick, or a drag or a release in another cell.
    pub(super) fn is_link_click_ended_by_mouse(&self, mouse_input: MouseInput) -> bool {
        let Some(waiting_link_click) = &self.waiting_link_click else {
            return false;
        };
        match mouse_input.mouse_kind {
            MouseKind::Press(_) | MouseKind::Scroll(_) => true,
            MouseKind::Drag(_) | MouseKind::Release(_) => {
                mouse_input.position != waiting_link_click.pressed_position
            }
            MouseKind::Motion => false,
        }
    }

    /// Whether a click waits and goes on waiting past `runtime_event`, an event
    /// that is no mouse event: `true` for a key release alone.
    pub(super) fn is_link_click_kept_by_event(&self, runtime_event: &RuntimeEvent) -> bool {
        let is_key_release = matches!(
            runtime_event,
            RuntimeEvent::KeyInput { key_input, .. }
                if key_input.key_event_kind == KeyEventKind::Release
        );
        self.waiting_link_click.is_some() && is_key_release
    }

    /// End the wait that `request_id` answers, and return what `pane_link`
    /// asks of this terminal, for a session of the saved server
    /// `server_reference`. An answer that no click waits for changes nothing
    /// and returns `None`.
    pub(super) fn take_click_answer(
        &mut self,
        request_id: u64,
        pane_link: PaneLink,
        server_reference: &str,
    ) -> Option<ClickAnswer> {
        let waiting_link_click = self
            .waiting_link_click
            .take_if(|waiting_link_click| waiting_link_click.request_id == request_id)?;
        let pane_id = waiting_link_click.pane_id;
        let has_windows_paths = self.session_os_family == OsFamily::Windows;
        let clicked_text = waiting_link_click.clicked_text.as_ref();
        match pane_link {
            PaneLink::NoLink => None,
            PaneLink::MissingPath { path_text } => (!waiting_link_click.is_mouse_reported)
                .then_some(ClickAnswer::NothingThere(path_text)),
            PaneLink::Uri { uri } => {
                let facts = ClickedTargetFacts {
                    server_reference: server_reference.to_string(),
                    is_named_on_screen: clicked_text.is_some_and(|clicked_text| {
                        clicked_text.is_url_shown(&uri, has_windows_paths)
                    }),
                    session_path: None,
                    session_os_family: self.session_os_family,
                };
                Some(ClickAnswer::Open(ClickedTarget {
                    pane_id,
                    open_target: ViewerOpenTarget::Url { url: uri },
                    facts,
                }))
            }
            PaneLink::SessionPath {
                path_names,
                file_uri,
                path_kind,
                link_text,
                ..
            } => {
                let is_named_on_screen =
                    clicked_text
                        .zip(path_names.last())
                        .is_some_and(|(clicked_text, file_name)| {
                            clicked_text.is_file_shown(&link_text, file_name, has_windows_paths)
                        });
                let facts = ClickedTargetFacts {
                    server_reference: server_reference.to_string(),
                    is_named_on_screen,
                    session_path: parse_session_path(&file_uri, self.session_os_family),
                    session_os_family: self.session_os_family,
                };
                let open_target = match path_kind {
                    SessionPathKind::Folder => ViewerOpenTarget::Folder { path_names },
                    SessionPathKind::File => ViewerOpenTarget::File { path_names },
                };
                Some(ClickAnswer::Open(ClickedTarget {
                    pane_id,
                    open_target,
                    facts,
                }))
            }
        }
    }

    /// End a wait whose time is over at `current_time`.
    pub(super) fn expire_link_click(&mut self, current_time: Instant) {
        self.waiting_link_click
            .take_if(|waiting_link_click| current_time >= waiting_link_click.gives_up_at);
    }

    /// How long after `current_time` the wait ends, or `None` when no click
    /// waits.
    pub(super) fn compute_next_link_click_wakeup(&self, current_time: Instant) -> Option<Duration> {
        self.waiting_link_click.as_ref().map(|waiting_link_click| {
            waiting_link_click
                .gives_up_at
                .saturating_duration_since(current_time)
        })
    }
}

/// Post `failure_text`, why a clicked target did not open, on `client` as a
/// `Warning`.
pub(super) fn post_clicked_failure(client: &mut Client, failure_text: &str) {
    client.post_core_notification(
        NotificationSeverity::Warning,
        failure_text,
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}

/// Post the line that the clicked path `path_text` names nothing on
/// `server_reference`.
///
/// Example: `No file or folder src/gone.rs on desk.`
pub(super) fn post_missing_path(client: &mut Client, path_text: &str, server_reference: &str) {
    client.post_core_notification(
        NotificationSeverity::Info,
        &sanitize_reported_text(&format!(
            "No file or folder {path_text} on {server_reference}."
        )),
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}

/// The sentence for `refusal` of the clicked `clicked_target` of its saved
/// server:
///
/// | Refusal | Text |
/// |---|---|
/// | `WrongTargetKind`, on a Windows viewer | `This Windows machine shows no folder of desk. For a copy, run `koshi download /home/user/report.pdf` in the pane.` |
/// | `SessionFolderUnavailable` | `Could not open main.rs: the folder of desk is not available. To see why, run `koshi folder desk` on this machine.` |
/// | `MissingOpener` | `Could not open main.rs: this machine has no xdg-open.` |
/// | `InvalidUrl` | `Could not open file://box/a: koshi opens no such address.` |
/// | `ForwardUnavailable` | `Could not open http://localhost:5173: its port is not forwarded.` |
/// | any other | `Could not open main.rs: no app on this machine opened it.` |
pub(super) fn format_clicked_failure_text(
    clicked_target: &ClickedTarget,
    refusal: &ViewerOpenRefusal,
) -> String {
    let target_name = match &clicked_target.open_target {
        ViewerOpenTarget::Url { url } => url.as_str(),
        ViewerOpenTarget::File { path_names } | ViewerOpenTarget::Folder { path_names } => {
            path_names.last().map_or("the folder", String::as_str)
        }
    };
    let server_name = clicked_target.facts.server_reference.as_str();
    let failure_text = match refusal {
        ViewerOpenRefusal::WrongTargetKind => {
            let session_path = clicked_target.facts.session_path.as_deref().map_or_else(
                || target_name.to_string(),
                |session_path| {
                    format_quoted_path(
                        session_path,
                        WordQuoting::Bare,
                        clicked_target.facts.session_os_family,
                    )
                },
            );
            format!(
                "This Windows machine shows no folder of {server_name}. For a copy, run `koshi download {session_path}` in the pane."
            )
        }
        ViewerOpenRefusal::SessionFolderUnavailable => format!(
            "Could not open {target_name}: the folder of {server_name} is not available. To see why, run `koshi folder {server_name}` on this machine."
        ),
        ViewerOpenRefusal::MissingOpener => {
            format!("Could not open {target_name}: this machine has no xdg-open.")
        }
        ViewerOpenRefusal::InvalidUrl => {
            format!("Could not open {target_name}: koshi opens no such address.")
        }
        ViewerOpenRefusal::ForwardUnavailable => {
            format!("Could not open {target_name}: its port is not forwarded.")
        }
        _ => format!("Could not open {target_name}: no app on this machine opened it."),
    };
    sanitize_reported_text(&failure_text)
}

/// The path that `file_uri` names on a session machine of
/// `session_os_family`. On Windows, a path with a drive reads with `\`.
/// `None` for a text that is no `file://` URI.
///
/// Example: `file://desk/home/user/my%20notes.md` gives
/// `/home/user/my notes.md`, and `file://desk/C:/src/x.txt` gives
/// `C:\src\x.txt` on Windows and `/C:/src/x.txt` on POSIX.
fn parse_session_path(file_uri: &str, session_os_family: OsFamily) -> Option<String> {
    let (_, url_path) = parse_file_url(file_uri)?;
    if session_os_family == OsFamily::Windows {
        if let Some(drive_path) = find_drive_path_in_url_path(&url_path) {
            return Some(drive_path.replace('/', "\\"));
        }
    }
    Some(url_path)
}

#[cfg(test)]
mod tests;
