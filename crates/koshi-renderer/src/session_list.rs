//! The session list: the box it sits in and the rows it draws.
//!
//! The list is at most 76 columns wide and 22 rows high, centered on the
//! viewer's screen, with one screen row free above and below it. Its frame
//! holds the title `Sessions`, the close button `✕` and the keys. The first
//! content row is the find row, and the rows of the list scroll below it:
//!
//! ```text
//! ╭ Sessions ─────────────────────────────── ✕ ╮
//! │ Find: / to type                            │
//! │ this machine                               │
//! │ ▌ quiet-lake              3 tabs  here     │
//! │     1 claude  ~/storefront       ● waiting │
//! │   + new session                            │
//! │ staging-1  no answer                       │
//! ╰ Enter open · / find · Esc close ───────────╯
//! ```

use koshi_core::geometry::{Rect, Size};
use koshi_core::ids::{SessionId, TabId};

use crate::floating_chrome::{compute_floating_content_rect, compute_floating_frame_top};
use crate::notification::{wrap_text_rows, wrap_word_rows_up_to};
use crate::render::get_text_width;

/// The title on the list's top border.
pub const SESSION_LIST_TITLE_TEXT: &str = "Sessions";

/// The most columns the list takes.
const MAX_LIST_COLUMN_COUNT: u16 = 76;

/// The most rows the list takes.
const MAX_LIST_ROW_COUNT: u16 = 22;

/// The fewest columns the list is drawn in.
const MIN_LIST_COLUMN_COUNT: u16 = 24;

/// The fewest rows the list is drawn in: two border rows, the find row and two
/// list rows.
const MIN_LIST_ROW_COUNT: u16 = 5;

/// The screen rows the list leaves free, above and below it together.
const SCREEN_MARGIN_ROW_COUNT: u16 = 2;

/// The blank cells of a list row around its text: one on each side.
const ROW_PADDING_COLUMN_COUNT: u16 = 2;

/// The blank cells before a note under a machine.
pub(crate) const NOTE_INDENT_COLUMN_COUNT: u16 = 4;

/// The blank cells between a machine's name and the text of its read.
pub(crate) const MACHINE_STATE_GAP_COLUMN_COUNT: u16 = 2;

/// A row that can be selected, named by what it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionListEntry {
    /// A session.
    Session {
        /// The machine, `0` for this one.
        machine_index: usize,
        /// The session.
        session_id: SessionId,
    },
    /// A tab of a session.
    Tab {
        /// The machine, `0` for this one.
        machine_index: usize,
        /// The session.
        session_id: SessionId,
        /// The tab.
        tab_id: TabId,
    },
    /// `+ new session` of a machine.
    NewSession {
        /// The machine, `0` for this one.
        machine_index: usize,
    },
}

/// One row of the list as it is drawn. Every text is filtered already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionListDrawnRow {
    /// The name of a machine, and the text of its read after it when that fits
    /// on the row, else empty.
    Machine {
        /// `this machine`, or the label of the saved server.
        machine_name: String,
        /// Such as `reading…` or `no answer`.
        state_text: String,
    },
    /// One row of a text under a machine.
    Note {
        /// The text of this row.
        note_text: String,
    },
    /// A session.
    Session {
        /// The row's entry.
        session_list_entry: SessionListEntry,
        /// The session's name.
        session_name: String,
        /// How many tabs it has.
        tab_count: usize,
        /// Whether a pane of it waits for a person.
        is_waiting: bool,
        /// Whether it is the session on the screen.
        is_shown: bool,
    },
    /// A tab of the session above.
    Tab {
        /// The row's entry.
        session_list_entry: SessionListEntry,
        /// The tab's number in its tab bar, from `1`.
        tab_number: usize,
        /// The name of its active pane, else its own name.
        tab_label: String,
        /// The folder of its active pane.
        pane_folder: Option<String>,
        /// Whether a pane of it waits for a person.
        is_waiting: bool,
    },
    /// `+ new session`.
    NewSession {
        /// The row's entry.
        session_list_entry: SessionListEntry,
    },
}

impl SessionListDrawnRow {
    /// The entry of a row that can be selected.
    #[must_use]
    pub fn find_session_list_entry(&self) -> Option<SessionListEntry> {
        match self {
            SessionListDrawnRow::Session {
                session_list_entry, ..
            }
            | SessionListDrawnRow::Tab {
                session_list_entry, ..
            }
            | SessionListDrawnRow::NewSession { session_list_entry } => Some(*session_list_entry),
            SessionListDrawnRow::Machine { .. } | SessionListDrawnRow::Note { .. } => None,
        }
    }
}

/// What one frame of the list shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionListContent {
    /// Every row, top to bottom.
    pub rows: Vec<SessionListDrawnRow>,
    /// The row drawn selected.
    pub selected_row_index: Option<usize>,
    /// The row drawn first under the find row.
    pub first_shown_row_index: usize,
    /// The text that filters the rows.
    pub filter_text: String,
    /// Whether the typed characters go to the filter.
    pub is_finding: bool,
}

/// Where the list and its parts sit on the viewer's screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionListLayout {
    /// The whole box, its border ring included.
    pub list_rect: Rect,
    /// The cells the title may take.
    pub title_rect: Option<Rect>,
    /// The close button `✕`.
    pub close_button_rect: Option<Rect>,
    /// The find row.
    pub find_rect: Rect,
    /// The rows of the list, at least two tall.
    pub body_rect: Rect,
}

impl SessionListLayout {
    /// The cells of one row that text takes: the body's columns less one blank
    /// column on each side.
    #[must_use]
    pub fn get_text_column_count(&self) -> u16 {
        self.body_rect
            .size
            .column_count
            .saturating_sub(ROW_PADDING_COLUMN_COUNT)
    }
}

/// The list's layout on a viewer of `viewport_size`, or `None` on a viewer
/// under `24` columns or `7` rows. A `40x12` viewer gives a `40x10` box at
/// `(0, 1)`, and an `80x24` viewer a `76x22` box at `(2, 1)`.
#[must_use]
pub fn find_session_list_layout(viewport_size: Size) -> Option<SessionListLayout> {
    let list_size = Size {
        column_count: viewport_size.column_count.min(MAX_LIST_COLUMN_COUNT),
        row_count: viewport_size
            .row_count
            .saturating_sub(SCREEN_MARGIN_ROW_COUNT)
            .min(MAX_LIST_ROW_COUNT),
    };
    if list_size.column_count < MIN_LIST_COLUMN_COUNT || list_size.row_count < MIN_LIST_ROW_COUNT {
        return None;
    }
    let list_rect =
        Rect::from_origin_and_size(viewport_size.compute_centered_origin(list_size), list_size);
    let frame_top = compute_floating_frame_top(list_rect);
    let content_rect = compute_floating_content_rect(list_rect);
    let mut find_rect = content_rect;
    find_rect.size.row_count = 1;
    let mut body_rect = content_rect;
    body_rect.origin.row += 1;
    body_rect.size.row_count -= 1;
    Some(SessionListLayout {
        list_rect,
        title_rect: frame_top.title_rect,
        close_button_rect: frame_top.close_button_rect,
        find_rect,
        body_rect,
    })
}

/// The rows of the machine `machine_name` whose read says `state_text`, in
/// rows `text_column_count` cells wide. The text stands after the name when
/// it fits there, else on note rows under it, wrapped at its spaces. No text
/// is cut.
#[must_use]
pub fn build_session_list_machine_rows(
    machine_name: &str,
    state_text: &str,
    text_column_count: u16,
) -> Vec<SessionListDrawnRow> {
    let name_and_state_column_count = get_text_width(machine_name)
        .saturating_add(MACHINE_STATE_GAP_COLUMN_COUNT)
        .saturating_add(get_text_width(state_text));
    let is_state_beside_name = name_and_state_column_count <= text_column_count;
    let name_rows =
        wrap_word_rows_up_to(machine_name.split(' '), " ", text_column_count, usize::MAX);
    let mut rows: Vec<SessionListDrawnRow> = name_rows
        .into_iter()
        .map(|machine_name| SessionListDrawnRow::Machine {
            machine_name,
            state_text: String::new(),
        })
        .collect();
    if is_state_beside_name {
        if let Some(SessionListDrawnRow::Machine {
            state_text: drawn_state_text,
            ..
        }) = rows.first_mut()
        {
            state_text.clone_into(drawn_state_text);
        }
    } else {
        rows.extend(build_session_list_note_rows(state_text, text_column_count));
    }
    rows
}

/// The note rows of `note_text` in rows `text_column_count` cells wide,
/// wrapped at its spaces. An empty text gives no row.
#[must_use]
pub fn build_session_list_note_rows(
    note_text: &str,
    text_column_count: u16,
) -> Vec<SessionListDrawnRow> {
    wrap_text_rows(
        note_text,
        text_column_count.saturating_sub(NOTE_INDENT_COLUMN_COUNT),
    )
    .into_iter()
    .map(|note_text| SessionListDrawnRow::Note { note_text })
    .collect()
}

#[cfg(test)]
mod tests;
