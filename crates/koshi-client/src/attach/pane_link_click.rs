//! A Ctrl+click on a file of the session's machine, from the press to the app
//! of this terminal that opens the file.
//!
//! 1. A left press with Ctrl and no other modifier on the content of the
//!    focused pane sends one `FindPaneLink` for the pressed cell. The mouse
//!    actions that this press and the events after it decide stay in the pile.
//! 2. An answer that names a file drops the pile and opens the file through
//!    the session folder. The program in the pane gets nothing of the click.
//!    When the text that this terminal showed at the press does not name the
//!    file ([`clicked_text`]), a question that names the file comes first, and
//!    only `Open` opens it.
//! 3. Any other answer sends the pile, and the program gets the click.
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
use koshi_core::text::{
    find_drive_path_in_url_path, parse_file_url, remove_refused_characters, sanitize_reported_text,
};
use koshi_ipc::protocol::{IpcRequestKind, PaneLink, ViewerOpenRefusal};
use koshi_ipc::transfer::OsFamily;
use koshi_link::remote_client::SavedServerHandle;
use koshi_runtime::runtime::event::RuntimeEvent;

use self::clicked_text::ClickedText;
use super::Uplink;
use crate::notification_history::format_waiting_questions_text;
use crate::paste_classifier::{format_quoted_path, WordQuoting};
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
    /// When the wait ends with no answer.
    gives_up_at: Instant,
}

/// A file of the session's machine that a person clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClickedFile {
    /// The path components, as [`PaneLink::SessionPath`] states them.
    pub(super) path_names: Vec<String>,
    /// The `file://` URI of the file.
    pub(super) file_uri: String,
    /// Whether the text that this terminal showed at the press names the file
    /// ([`ClickedText::is_file_shown`]).
    pub(super) is_name_shown: bool,
}

impl ClickedFile {
    /// The file's own name, or `the file` for a path with no name.
    fn get_file_name(&self) -> &str {
        self.path_names.last().map_or("the file", String::as_str)
    }
}

impl Uplink {
    /// Ask the session for the link at `grid_position` in `pane_id`, and make the
    /// press on the screen cell `pressed_position` the click that waits for the
    /// answer. `clicked_text` is the text that this terminal shows there.
    pub(super) fn send_link_click(
        &mut self,
        pane_id: PaneId,
        grid_position: GridPosition,
        clicked_text: Option<ClickedText>,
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

    /// End the wait that `request_id` answers, and return the file when
    /// `pane_link` names one. An answer that no click waits for changes nothing
    /// and returns `None`.
    pub(super) fn take_clicked_file(
        &mut self,
        request_id: u64,
        pane_link: PaneLink,
    ) -> Option<ClickedFile> {
        let waiting_link_click = self
            .waiting_link_click
            .take_if(|waiting_link_click| waiting_link_click.request_id == request_id)?;
        let PaneLink::SessionPath {
            path_names,
            file_uri,
            link_text,
            ..
        } = pane_link
        else {
            return None;
        };
        let is_name_shown = match (&waiting_link_click.clicked_text, path_names.last()) {
            (Some(clicked_text), Some(file_name)) => {
                let has_windows_paths = parse_session_path(&file_uri)
                    .is_some_and(|(_, os_family)| os_family == OsFamily::Windows);
                clicked_text.is_file_shown(&link_text, file_name, has_windows_paths)
            }
            _ => false,
        };
        Some(ClickedFile {
            path_names,
            file_uri,
            is_name_shown,
        })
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

/// Post `failure_text`, why a clicked file did not open, on `client` as a
/// `Warning`.
pub(super) fn post_clicked_file_failure(client: &mut Client, failure_text: &str) {
    client.post_core_notification(
        NotificationSeverity::Warning,
        failure_text,
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}

/// Why `clicked_file` of the server `saved_server_handle` follows did not open,
/// for the person who clicked it.
pub(super) fn format_clicked_file_failure(
    clicked_file: &ClickedFile,
    saved_server_handle: &SavedServerHandle,
    refusal: &ViewerOpenRefusal,
) -> String {
    format_clicked_file_failure_text(
        clicked_file,
        &resolve_server_reference(saved_server_handle),
        refusal,
    )
}

/// The question whether to open `clicked_file` of the server
/// `saved_server_handle` follows, when the clicked text does not name it.
pub(super) fn format_clicked_file_question(
    clicked_file: &ClickedFile,
    saved_server_handle: &SavedServerHandle,
) -> String {
    format_clicked_file_question_text(clicked_file, &resolve_server_reference(saved_server_handle))
}

/// Why `clicked_file` did not open while no more question could be posted.
///
/// Example: `could not open run.sh: 255 questions wait in this terminal`.
pub(super) fn format_unasked_clicked_file(clicked_file: &ClickedFile) -> String {
    sanitize_reported_text(&format!(
        "could not open {}: {}",
        clicked_file.get_file_name(),
        format_waiting_questions_text()
    ))
}

/// The server `saved_server_handle` follows as this machine saved it, or its
/// first known address when the store gives no such server.
fn resolve_server_reference(saved_server_handle: &SavedServerHandle) -> String {
    saved_server_handle.refresh_saved_server().map_or_else(
        |_| {
            let known_addresses = saved_server_handle.list_known_addresses();
            known_addresses.get_first_address().to_string()
        },
        |saved_server| saved_server.get_server_reference().to_string(),
    )
}

/// The question about `clicked_file` on the server `server_reference`, the name
/// before the path.
///
/// Example: `Open run.sh of desk? The text you clicked may name another file.
/// The file is /home/user/run.sh`.
fn format_clicked_file_question_text(clicked_file: &ClickedFile, server_reference: &str) -> String {
    let file_name = clicked_file.get_file_name();
    let session_path = parse_session_path(&clicked_file.file_uri)
        .map_or_else(|| file_name.to_string(), |(session_path, _)| session_path);
    remove_refused_characters(&format!(
        "Open {file_name} of {server_reference}? The text you clicked may name another file. \
         The file is {session_path}"
    ))
}

/// The sentence for `refusal` of `clicked_file` on the server
/// `server_reference`:
///
/// | Refusal | Text |
/// |---|---|
/// | `WrongTargetKind`, on a Windows viewer | `this Windows machine shows no folder of desk; koshi download /home/user/report.pdf in the pane brings a copy` |
/// | `SessionFolderUnavailable` | `could not open main.rs: the folder of desk is not available; koshi folder desk on this machine says why` |
/// | `MissingOpener` | `could not open main.rs: this machine has no xdg-open` |
/// | any other | `could not open main.rs: no app on this machine opened it` |
fn format_clicked_file_failure_text(
    clicked_file: &ClickedFile,
    server_reference: &str,
    refusal: &ViewerOpenRefusal,
) -> String {
    let file_name = clicked_file.get_file_name();
    let failure_text = match refusal {
        ViewerOpenRefusal::WrongTargetKind => {
            let session_path = format_session_path_word(&clicked_file.file_uri)
                .unwrap_or_else(|| file_name.to_string());
            format!(
                "this Windows machine shows no folder of {server_reference}; koshi download \
                 {session_path} in the pane brings a copy"
            )
        }
        ViewerOpenRefusal::SessionFolderUnavailable => format!(
            "could not open {file_name}: the folder of {server_reference} is not available; koshi \
             folder {server_reference} on this machine says why"
        ),
        ViewerOpenRefusal::MissingOpener => {
            format!("could not open {file_name}: this machine has no xdg-open")
        }
        _ => format!("could not open {file_name}: no app on this machine opened it"),
    };
    sanitize_reported_text(&failure_text)
}

/// The path that `file_uri` names on the session's machine, and the system
/// whose form it has: Windows for a path with a drive. `None` for a text that
/// is no `file://` URI.
///
/// Example: `file://desk/home/user/my%20notes.md` gives
/// `/home/user/my notes.md`, and `file://desk/C:/src/x.txt` gives
/// `C:\src\x.txt`.
fn parse_session_path(file_uri: &str) -> Option<(String, OsFamily)> {
    let (_, url_path) = parse_file_url(file_uri)?;
    Some(match find_drive_path_in_url_path(&url_path) {
        Some(drive_path) => (drive_path.replace('/', "\\"), OsFamily::Windows),
        None => (url_path, OsFamily::Posix),
    })
}

/// The path that `file_uri` names, as one word of a command line on the
/// session's machine. `None` for a text that is no `file://` URI.
///
/// Example: `file://desk/home/user/my%20notes.md` gives
/// `/home/user/my\ notes.md`, and `file://desk/C:/a%20b/x.txt` gives
/// `"C:\a b\x.txt"`.
fn format_session_path_word(file_uri: &str) -> Option<String> {
    let (session_path, session_os_family) = parse_session_path(file_uri)?;
    Some(format_quoted_path(
        &session_path,
        WordQuoting::Bare,
        session_os_family,
    ))
}

#[cfg(test)]
mod tests;
