//! The name and the folder of a pane, and the read of the folder of a pane
//! process.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use koshi_core::ids::PaneId;
use koshi_core::text::sanitize_reported_text;
use koshi_pane::pane::state::PaneRecord;
use koshi_terminal::state::TerminalState;

use crate::runtime::command::is_local_host;
use crate::server::Server;

#[cfg(test)]
pub(crate) mod tests;

/// The shortest time between two reads of the folder of one pane process.
pub(crate) const PROCESS_FOLDER_READ_INTERVAL: Duration = Duration::from_secs(1);

/// What names one pane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PaneLabel {
    /// The name, as [`resolve_pane_label`] gives it.
    pub(crate) pane_name: Option<String>,
    /// The folder, as [`resolve_pane_label`] gives it.
    pub(crate) pane_folder: Option<String>,
}

/// The last read of the folder of one pane process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessFolder {
    /// The folder, or `None` when the system did not tell it.
    path: Option<PathBuf>,
    /// The time of the read.
    read_at: Instant,
}

/// The name and the folder of a pane, from its terminal, its record and the
/// last read of its process folder. Each is bounded and filtered by
/// [`sanitize_reported_text`], and `None` when it has no text left.
///
/// The name is the program's OSC 0/1/2 title without the path of the program
/// the pane was started with ([`strip_program_path`]), else the file name of
/// that program. The folder is the OSC 7 folder, else
/// `process_folder`. An OSC 7 folder that names another host reads
/// `host:/path`. A folder on this machine starts with `~` in place of the home
/// directory.
///
/// Example: a pane that runs `/bin/zsh` with no title in
/// `/home/user/api`, with home `/home/user`, gives `zsh` and `~/api`.
pub(crate) fn resolve_pane_label(
    terminal_state: Option<&TerminalState>,
    pane_record: Option<&PaneRecord>,
    process_folder: Option<&ProcessFolder>,
) -> PaneLabel {
    let keep_text = |text: String| (!text.is_empty()).then_some(text);
    let program_name = pane_record
        .and_then(|pane_record| match &pane_record.spawn_spec {
            Some(spawn_spec) => Some(&spawn_spec.program),
            None => pane_record.shell_program.as_ref(),
        })
        .and_then(|program_path| program_path.file_name())
        .and_then(|file_name| keep_text(sanitize_reported_text(&file_name.to_string_lossy())));
    let pane_name = terminal_state
        .and_then(TerminalState::get_title)
        .map(|title| strip_program_path(title, program_name.as_deref().unwrap_or("")))
        .and_then(|title| keep_text(sanitize_reported_text(title)))
        .or(program_name);
    let reported_folder = terminal_state.and_then(TerminalState::get_current_working_directory);
    let pane_folder = match reported_folder {
        Some(reported_folder) => {
            let folder_path = reported_folder.get_working_directory_path();
            match reported_folder.get_host() {
                Some(host) if !is_local_host(Some(host)) => keep_text(sanitize_reported_text(
                    &format!("{host}:{}", folder_path.display()),
                )),
                _ => keep_text(format_display_path(folder_path)),
            }
        }
        None => process_folder
            .and_then(|process_folder| process_folder.path.as_deref())
            .and_then(|folder_path| keep_text(format_display_path(folder_path))),
    };
    PaneLabel {
        pane_name,
        pane_folder,
    }
}

/// The part of `title` that says more than the path of the program
/// `program_name`. Windows titles a console with the path of its program, and
/// `cmd.exe` adds ` - ` and the command that runs. The letter case and a
/// `.exe` at the end do not matter. Every other title is returned whole.
///
/// Example: with `cmd.exe`, `C:\Windows\system32\cmd.exe` gives an empty text,
/// `C:\Windows\system32\cmd.exe - ping host` gives `ping host`, and
/// `C:\tools\top.exe` stays whole.
fn strip_program_path<'title>(title: &'title str, program_name: &str) -> &'title str {
    let (program_path, command_text) = title.split_once(" - ").unwrap_or((title, ""));
    let is_drive_path = matches!(
        program_path.as_bytes(),
        [drive_letter, b':', b'\\', ..] if drive_letter.is_ascii_alphabetic()
    );
    let Some((_, file_name)) = program_path.rsplit_once('\\') else {
        return title;
    };
    let strip_extension = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.strip_suffix(".exe").unwrap_or(&name).to_owned()
    };
    if is_drive_path && strip_extension(file_name) == strip_extension(program_name) {
        command_text
    } else {
        title
    }
}

impl Server {
    /// The name and the folder of `pane_id` ([`resolve_pane_label`]).
    pub(crate) fn resolve_pane_label(&self, pane_id: PaneId) -> PaneLabel {
        resolve_pane_label(
            self.terminal_engine_by_pane_id
                .get(&pane_id)
                .map(|terminal_engine| terminal_engine.get_terminal_state()),
            self.get_session_for_pane(pane_id)
                .and_then(|session| session.panes.get_pane_record_by_id(pane_id)),
            self.process_folder_by_pane_id.get(&pane_id),
        )
    }

    /// Read the folder of the process of `pane_id` at `current_time`, unless
    /// the pane reports its folder through OSC 7 or this platform has no
    /// lookup. A read inside [`PROCESS_FOLDER_READ_INTERVAL`] of the last one
    /// waits: it runs at the end of that interval
    /// ([`advance_due_pane_renders`](Self::advance_due_pane_renders)).
    ///
    /// Returns whether the folder that was read differs from the one before.
    pub(crate) fn refresh_process_folder(
        &mut self,
        pane_id: PaneId,
        current_time: Instant,
    ) -> bool {
        let is_folder_reported =
            self.terminal_engine_by_pane_id
                .get(&pane_id)
                .is_some_and(|terminal_engine| {
                    terminal_engine
                        .get_terminal_state()
                        .get_current_working_directory()
                        .is_some()
                });
        if is_folder_reported || !koshi_pty::working_directory::IS_PROCESS_FOLDER_READABLE {
            self.pane_folder_read_deadlines
                .set_pane_render_deadline(pane_id, None);
            return false;
        }
        let last_read = self.process_folder_by_pane_id.get(&pane_id);
        if let Some(last_read) = last_read {
            let next_read_at = last_read.read_at + PROCESS_FOLDER_READ_INTERVAL;
            if current_time < next_read_at {
                self.pane_folder_read_deadlines
                    .set_pane_render_deadline(pane_id, Some(next_read_at));
                return false;
            }
        }
        let previous_path = last_read.and_then(|last_read| last_read.path.clone());
        let path = self.get_pty_backend().find_live_working_directory(pane_id);
        let is_folder_changed = path != previous_path;
        self.process_folder_by_pane_id.insert(
            pane_id,
            ProcessFolder {
                path,
                read_at: current_time,
            },
        );
        self.pane_folder_read_deadlines
            .set_pane_render_deadline(pane_id, None);
        is_folder_changed
    }
}

/// One path as folder text: the user's home directory prefix shortened to `~`,
/// then bounded and filtered by [`sanitize_reported_text`].
///
/// `/tmp/a\u{7f}b` results in `/tmp/ab`.
fn format_display_path(display_path: &Path) -> String {
    sanitize_reported_text(&shorten_home_path(display_path, get_home_path_text()))
}

/// The home directory as display text, read from the environment on the first
/// call and reused — `HOME`, or `USERPROFILE` on Windows. `None` when neither
/// is set, which leaves every path whole. A change to either variable after the
/// first call does not alter the stored value.
fn get_home_path_text() -> Option<&'static str> {
    static HOME: OnceLock<Option<String>> = OnceLock::new();
    HOME.get_or_init(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home_path| std::path::Path::new(&home_path).display().to_string())
    })
    .as_deref()
}

/// The `~`-shortening behind [`format_display_path`], with the home directory
/// passed in. The prefix must end on a path boundary — a sibling like
/// `/home/user2` next to home `/home/user` stays whole.
fn shorten_home_path(display_path: &std::path::Path, home_path_text: Option<&str>) -> String {
    let display_path_text = display_path.display().to_string();
    if let Some(home_path_text) = home_path_text {
        if let Some(relative_path_text) = display_path_text.strip_prefix(home_path_text) {
            if relative_path_text.is_empty()
                || relative_path_text.starts_with('/')
                || relative_path_text.starts_with('\\')
            {
                return format!("~{relative_path_text}");
            }
        }
    }
    display_path_text
}
