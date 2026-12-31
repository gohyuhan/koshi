//! Where the parts of floating chrome sit inside an outer rect.
//!
//! The floating pane tray, the notification center, the toast, the keybinding
//! hint popup and the prompt card draw a one-cell border ring. The top border
//! holds the title, and the close button `✕` on every one but the prompt card.
//! The bottom border holds the keys, or the answers of a toast's question. The
//! content fills the rest:
//!
//! ```text
//! ╭ Notifications ─── ✕ ╮   row 0: top border, title and close button
//! │ content             │   rows 1 to the last but one
//! ╰ ↑↓ move · Esc close ╯   last row: bottom border and keys
//! ```
//!
//! A floating pane draws a titlebar strip on its first row: the grab handle
//! `⣿⣿`, the pin toggle, the minimize button and the close button, with no
//! border and no title. Its layout tree fills the rows below the strip, each
//! pane in its own box:
//!
//! ```text
//!  ⣿⣿                     [ ]  –  ✕     row 0: titlebar strip
//! ╭─── vim ───────╮╭─── htop ──────╮    rows 1 to the last: layout area
//! │               ││               │
//! ╰───────────────╯╰───────────────╯
//! ```
//!
//! Every rect here counts the same cells as the outer rect it comes from.

use koshi_core::constant::FLOATING_TITLEBAR_STRIP_ROW_COUNT;
use koshi_core::geometry::{Point, Rect, Size};

/// The cells the frame of the tray, the notification center and the keybinding
/// hint popup takes from its outer size: one border column on each side, and
/// the top and bottom border rows. A `40x12` box holds `38x10` cells of
/// content.
pub const FLOATING_CHROME_SIZE: Size = Size {
    column_count: 2,
    row_count: 2,
};

/// The column, counted from the outer rect's left edge, where the title
/// starts: one blank cell after the top-left corner.
const TITLE_START_COLUMN: u16 = 2;

/// The blank cells between the title and the close button.
const TITLE_CONTROL_GAP_COLUMN_COUNT: u16 = 2;

/// The column of the close button `✕`, counted back from the outer rect's
/// right edge: one blank cell sits between it and the top-right corner.
const CLOSE_BUTTON_RIGHT_COLUMN_OFFSET: u16 = 3;

/// The column, counted from a floating pane's left edge, of the grab handle
/// `⣿⣿` on its titlebar strip: one blank cell after the edge.
const STRIP_GRAB_HANDLE_START_COLUMN: u16 = 1;

/// The cells the grab handle `⣿⣿` takes.
const STRIP_GRAB_HANDLE_COLUMN_COUNT: u16 = 2;

/// The first column, counted from a floating pane's left edge, where a strip
/// control may start: two blank cells after the grab handle.
const STRIP_FIRST_CONTROL_COLUMN: u16 = 5;

/// The column of the close button `✕` on a floating pane's strip, counted
/// back from its right edge: one blank cell sits after it.
const STRIP_CLOSE_BUTTON_RIGHT_COLUMN_OFFSET: u16 = 2;

/// The column of the minimize button `–` on a floating pane's strip, counted
/// back from its right edge.
const STRIP_MINIMIZE_BUTTON_RIGHT_COLUMN_OFFSET: u16 = 5;

/// The first column of the pin toggle on a floating pane's strip, counted back
/// from its right edge.
const STRIP_PIN_TOGGLE_RIGHT_COLUMN_OFFSET: u16 = 10;

/// The cells the pin toggle takes: `[ ]` and one blank cell, or `[⚪]`.
const STRIP_PIN_TOGGLE_COLUMN_COUNT: u16 = 4;

/// One entry of the keys on a frame's bottom border: the core actions whose
/// keys it shows, and the verb after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameKey {
    /// The core action names, such as `select-newer-notification`. The entry
    /// shows one key of each, side by side.
    pub action_names: &'static [&'static str],
    /// The verb after the keys: `move`.
    pub verb: &'static str,
}

/// The entry that names the key that shows every key.
const SHOW_KEYS_FRAME_KEY: FrameKey = FrameKey {
    action_names: &["toggle-keybinding-hint-popup"],
    verb: "keys",
};

/// The keys on the notification center's bottom border.
pub const NOTIFICATION_CENTER_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &["undo-notification-clear"],
        verb: "undo",
    },
    FrameKey {
        action_names: &["select-newer-notification", "select-older-notification"],
        verb: "move",
    },
    FrameKey {
        action_names: &["open-selected-notification"],
        verb: "open",
    },
    FrameKey {
        action_names: &["clear-notifications"],
        verb: "clear",
    },
    SHOW_KEYS_FRAME_KEY,
    FrameKey {
        action_names: &["close-notification-center"],
        verb: "close",
    },
];

/// The keys on the session list's bottom border.
pub const SESSION_LIST_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &[
            "select-previous-session-list-row",
            "select-next-session-list-row",
        ],
        verb: "move",
    },
    FrameKey {
        action_names: &["open-selected-session-list-row"],
        verb: "open",
    },
    FrameKey {
        action_names: &["find-in-session-list"],
        verb: "find",
    },
    FrameKey {
        action_names: &["start-session-from-list"],
        verb: "new",
    },
    FrameKey {
        action_names: &["reload-session-list"],
        verb: "read again",
    },
    SHOW_KEYS_FRAME_KEY,
    FrameKey {
        action_names: &["close-session-list"],
        verb: "close",
    },
];

/// The keys on the session list's bottom border while the typed characters
/// filter it.
pub const SESSION_LIST_FIND_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &["open-selected-session-list-row"],
        verb: "open",
    },
    FrameKey {
        action_names: &["close-session-list"],
        verb: "clear find",
    },
];

/// The keys on the floating pane tray's bottom border.
pub const FLOATING_PANE_TRAY_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &[
            "select-tray-tile-left",
            "select-tray-tile-down",
            "select-tray-tile-up",
            "select-tray-tile-right",
        ],
        verb: "move",
    },
    FrameKey {
        action_names: &["activate-selected-tray-tile"],
        verb: "open",
    },
    FrameKey {
        action_names: &["toggle-minimize-all-floating-panes"],
        verb: "minimize all",
    },
    SHOW_KEYS_FRAME_KEY,
    FrameKey {
        action_names: &["close-floating-pane-tray"],
        verb: "close",
    },
];

/// The keys on the keybinding hint popup's bottom border.
pub const KEYBINDING_HINT_POPUP_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &[
            "scroll-keybinding-hint-popup-up",
            "scroll-keybinding-hint-popup-down",
        ],
        verb: "scroll",
    },
    FrameKey {
        action_names: &["close-keybinding-hint-popup"],
        verb: "close",
    },
];

/// The keys on the file upload question card's bottom border.
pub const FILE_UPLOAD_QUESTION_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &["upload-pasted-files"],
        verb: "upload",
    },
    FrameKey {
        action_names: &["paste-pasted-text"],
        verb: "paste text",
    },
];

/// The keys on the file upload progress card's bottom border.
pub const FILE_UPLOAD_PROGRESS_FRAME_KEYS: &[FrameKey] = &[FrameKey {
    action_names: &["stop-file-upload"],
    verb: "stop",
}];

/// The keys on the bottom border of the question before an Enter or a paste.
pub const SEND_ENTER_QUESTION_FRAME_KEYS: &[FrameKey] = &[
    FrameKey {
        action_names: &["send-enter"],
        verb: "send",
    },
    FrameKey {
        action_names: &["cancel-enter"],
        verb: "cancel",
    },
];

/// The columns a control with one blank cell on each side takes, such as
/// ` ✕ `.
const FRAME_CONTROL_COLUMN_COUNT: u16 = 3;

/// The click cells of the close control ` ✕ ` on the top border of
/// `outer_rect`, at least 10 columns wide: its `✕` sits where
/// [`compute_floating_frame_top`] puts the close button. A `24`-column box at
/// `(56, 1)` gives `(76, 1)` `3x1`.
pub(crate) fn compute_frame_close_control_rect(outer_rect: Rect) -> Rect {
    Rect::from_origin_and_size(
        Point {
            column: outer_rect.origin.column + outer_rect.size.column_count
                - CLOSE_BUTTON_RIGHT_COLUMN_OFFSET
                - 1,
            row: outer_rect.origin.row,
        },
        Size {
            column_count: FRAME_CONTROL_COLUMN_COUNT,
            row_count: 1,
        },
    )
}

/// The click cells of the focus control ` ↗ `, left of the close control
/// ([`compute_frame_close_control_rect`]). A `24`-column box at `(56, 1)`
/// gives `(73, 1)` `3x1`.
pub(crate) fn compute_frame_focus_control_rect(outer_rect: Rect) -> Rect {
    let mut focus_rect = compute_frame_close_control_rect(outer_rect);
    focus_rect.origin.column -= FRAME_CONTROL_COLUMN_COUNT;
    focus_rect
}

/// The content rect of the frame whose outer rect is `outer_rect`: one cell in
/// from the border on each side, never below `0` on either axis. Outer
/// `(24, 8)` `72x22` → content `(25, 9)` `70x20`.
#[must_use]
pub fn compute_floating_content_rect(outer_rect: Rect) -> Rect {
    Rect::from_origin_and_size(
        Point {
            column: outer_rect.origin.column.saturating_add(1),
            row: outer_rect.origin.row.saturating_add(1),
        },
        Size {
            column_count: outer_rect
                .size
                .column_count
                .saturating_sub(FLOATING_CHROME_SIZE.column_count),
            row_count: outer_rect
                .size
                .row_count
                .saturating_sub(FLOATING_CHROME_SIZE.row_count),
        },
    )
}

/// The cells of the parts of the top border of a frame, each one row tall. A
/// part with no room is `None`, and its cells are plain border cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FloatingFrameTop {
    /// The cells the title may take, at least one.
    pub(crate) title_rect: Option<Rect>,
    /// The close button `✕`, one cell.
    pub(crate) close_button_rect: Option<Rect>,
}

/// The top border parts of the frame whose outer rect is `outer_rect`.
///
/// The top border reads `╭ <title> ─ ✕ ╮`: the title from column 2, and the
/// close button 3 columns in from the right edge. The close button shows from
/// a width of 5 columns. Two blank cells separate the title from the close
/// button: a title shows beside it from a width of 8 columns.
///
/// An outer rect shorter than 2 rows has no frame: every part is `None`.
///
/// A `24x22` outer rect at `(0, 0)` gives the title at `(2, 0)` `17x1` and
/// close at `(21, 0)`.
#[must_use]
pub(crate) fn compute_floating_frame_top(outer_rect: Rect) -> FloatingFrameTop {
    let outer_column_count = outer_rect.size.column_count;
    if outer_rect.size.row_count < FLOATING_CHROME_SIZE.row_count {
        return FloatingFrameTop {
            title_rect: None,
            close_button_rect: None,
        };
    }
    let build_frame_top_rect = |start_column: u16, part_column_count: u16| {
        Rect::from_origin_and_size(
            Point {
                column: outer_rect.origin.column.saturating_add(start_column),
                row: outer_rect.origin.row,
            },
            Size {
                column_count: part_column_count,
                row_count: 1,
            },
        )
    };
    let close_button_column = (outer_column_count
        >= CLOSE_BUTTON_RIGHT_COLUMN_OFFSET + TITLE_START_COLUMN)
        .then(|| outer_column_count - CLOSE_BUTTON_RIGHT_COLUMN_OFFSET);
    let title_end_column = match close_button_column {
        Some(close_button_column) => close_button_column - TITLE_CONTROL_GAP_COLUMN_COUNT,
        None => outer_column_count.saturating_sub(2),
    };
    FloatingFrameTop {
        title_rect: (title_end_column > TITLE_START_COLUMN).then(|| {
            build_frame_top_rect(TITLE_START_COLUMN, title_end_column - TITLE_START_COLUMN)
        }),
        close_button_rect: close_button_column
            .map(|start_column| build_frame_top_rect(start_column, 1)),
    }
}

/// The cells of the parts of a floating pane's titlebar strip, each one row
/// tall on the strip row. A part with no room is `None`, and its cells are
/// plain strip cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FloatingPaneStrip {
    /// The grab handle `⣿⣿`, two cells.
    pub(crate) grab_handle_rect: Option<Rect>,
    /// The pin toggle, four cells: `[ ]` and one blank cell, or `[⚪]`.
    pub(crate) pin_toggle_rect: Option<Rect>,
    /// The minimize button `–`, one cell.
    pub(crate) minimize_button_rect: Option<Rect>,
    /// The close button `✕`, one cell.
    pub(crate) close_button_rect: Option<Rect>,
}

/// The strip parts of a floating pane whose outer rect is `outer_rect`.
///
/// The strip row reads ` ⣿⣿  …  [ ]  –  ✕ `: the grab handle in columns 1
/// and 2, and the controls counted back from the right edge: the close button
/// 2 columns in, the minimize button 5 and the 4-cell pin toggle 10. A control
/// is drawn only when it starts at column 5 or further right, two blank cells
/// after the handle. A narrow strip drops the pin toggle first, then the
/// minimize button, then the close button: the close button shows from 7
/// columns, the minimize button from 10 and the pin toggle from 15. The grab
/// handle shows from 3 columns.
///
/// An outer rect with no row has no strip: every part is `None`.
///
/// A `38x12` outer rect at `(0, 0)` gives the handle at `(1, 0)`, the pin
/// toggle at `(28, 0)`, minimize at `(33, 0)` and close at `(36, 0)`.
#[must_use]
pub(crate) fn compute_floating_pane_strip(outer_rect: Rect) -> FloatingPaneStrip {
    let outer_column_count = outer_rect.size.column_count;
    if outer_rect.size.row_count < FLOATING_TITLEBAR_STRIP_ROW_COUNT {
        return FloatingPaneStrip {
            grab_handle_rect: None,
            pin_toggle_rect: None,
            minimize_button_rect: None,
            close_button_rect: None,
        };
    }
    let build_strip_rect = |start_column: u16, part_column_count: u16| {
        Rect::from_origin_and_size(
            Point {
                column: outer_rect.origin.column.saturating_add(start_column),
                row: outer_rect.origin.row,
            },
            Size {
                column_count: part_column_count,
                row_count: 1,
            },
        )
    };
    let find_control_column = |right_column_offset: u16| {
        (outer_column_count >= right_column_offset + STRIP_FIRST_CONTROL_COLUMN)
            .then(|| outer_column_count - right_column_offset)
    };
    let has_grab_handle_room =
        outer_column_count >= STRIP_GRAB_HANDLE_START_COLUMN + STRIP_GRAB_HANDLE_COLUMN_COUNT;
    FloatingPaneStrip {
        grab_handle_rect: has_grab_handle_room.then(|| {
            build_strip_rect(
                STRIP_GRAB_HANDLE_START_COLUMN,
                STRIP_GRAB_HANDLE_COLUMN_COUNT,
            )
        }),
        pin_toggle_rect: find_control_column(STRIP_PIN_TOGGLE_RIGHT_COLUMN_OFFSET)
            .map(|start_column| build_strip_rect(start_column, STRIP_PIN_TOGGLE_COLUMN_COUNT)),
        minimize_button_rect: find_control_column(STRIP_MINIMIZE_BUTTON_RIGHT_COLUMN_OFFSET)
            .map(|start_column| build_strip_rect(start_column, 1)),
        close_button_rect: find_control_column(STRIP_CLOSE_BUTTON_RIGHT_COLUMN_OFFSET)
            .map(|start_column| build_strip_rect(start_column, 1)),
    }
}

/// The cell where a floating pane's layout area starts: the first cell of the
/// row below its titlebar strip. Outer origin `(24, 8)` → `(24, 9)`.
#[must_use]
pub fn compute_floating_pane_layout_origin(outer_rect: Rect) -> Point {
    Point {
        column: outer_rect.origin.column,
        row: outer_rect
            .origin
            .row
            .saturating_add(FLOATING_TITLEBAR_STRIP_ROW_COUNT),
    }
}

#[cfg(test)]
mod tests;
