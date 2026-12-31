//! The prompt card, drawn at the bottom of the pane area: the question a paste
//! of files can open, the progress of an upload, and the question before an
//! Enter goes to a pane after typed input was lost. This module places the card
//! and its buttons; [`crate::render_frame`] draws it.

use std::sync::Arc;

use ratatui::layout::Rect as RatatuiRect;

use koshi_core::geometry::{Point, Rect, Size};

use crate::notification::{build_row_rect, wrap_text_rows};
use crate::render::get_text_width;

/// The file upload question's button that uploads the pasted files.
pub const UPLOAD_BUTTON_TEXT: &str = "[Upload]";

/// The file upload question's button that pastes the text as it was pasted.
pub const PASTE_TEXT_BUTTON_TEXT: &str = "[Paste the text]";

/// The progress card's button that stops the upload.
pub const STOP_BUTTON_TEXT: &str = "[Stop]";

/// The send-Enter question's button that sends the withheld Enter.
pub const SEND_ENTER_BUTTON_TEXT: &str = "[Send Enter]";

/// The send-Enter question's button that sends the withheld paste.
pub const SEND_PASTE_BUTTON_TEXT: &str = "[Send paste]";

/// The send-Enter question's button that sends nothing.
pub const CANCEL_BUTTON_TEXT: &str = "[Cancel]";

/// The blank cells between the card's text and its first button, and between
/// two buttons.
const CARD_GAP_COLUMN_COUNT: u16 = 2;

/// The rows of a card with its buttons beside its text: the top border, one
/// row, the bottom border.
const CARD_ROW_COUNT: u16 = 3;

/// Which prompt card a viewer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCardKind {
    /// The file upload question, with [`UPLOAD_BUTTON_TEXT`] and
    /// [`PASTE_TEXT_BUTTON_TEXT`].
    FileUploadQuestion,
    /// The file upload progress, with [`STOP_BUTTON_TEXT`].
    FileUploadProgress,
    /// The question whether a withheld Enter goes to the pane, with
    /// [`SEND_ENTER_BUTTON_TEXT`] and [`CANCEL_BUTTON_TEXT`].
    SendEnterQuestion,
    /// The question whether a withheld paste that holds a line break goes to
    /// the pane, with [`SEND_PASTE_BUTTON_TEXT`] and [`CANCEL_BUTTON_TEXT`].
    SendPasteQuestion,
}

/// One button of a prompt card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCardButton {
    /// [`UPLOAD_BUTTON_TEXT`]: runs `core:upload-pasted-files`.
    Upload,
    /// [`PASTE_TEXT_BUTTON_TEXT`]: runs `core:paste-pasted-text`.
    PasteText,
    /// [`STOP_BUTTON_TEXT`]: runs `core:stop-file-upload`.
    Stop,
    /// [`SEND_ENTER_BUTTON_TEXT`]: runs `core:send-enter`.
    SendEnter,
    /// [`SEND_PASTE_BUTTON_TEXT`]: runs `core:send-enter`.
    SendPaste,
    /// [`CANCEL_BUTTON_TEXT`]: runs `core:cancel-enter`.
    Cancel,
}

impl PromptCardButton {
    /// The text the button shows.
    #[must_use]
    pub fn get_button_text(self) -> &'static str {
        match self {
            PromptCardButton::Upload => UPLOAD_BUTTON_TEXT,
            PromptCardButton::PasteText => PASTE_TEXT_BUTTON_TEXT,
            PromptCardButton::Stop => STOP_BUTTON_TEXT,
            PromptCardButton::SendEnter => SEND_ENTER_BUTTON_TEXT,
            PromptCardButton::SendPaste => SEND_PASTE_BUTTON_TEXT,
            PromptCardButton::Cancel => CANCEL_BUTTON_TEXT,
        }
    }
}

/// The prompt card one frame draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptCard {
    /// Which card it is.
    pub card_kind: PromptCardKind,
    /// The text the card reads, such as `Upload a.png (2.0 kB) to desk?`.
    pub card_text: Arc<str>,
    /// The button the viewer's pointer is over, drawn in the hover style.
    pub hovered_button: Option<PromptCardButton>,
}

impl PromptCardKind {
    /// The card's buttons, left to right.
    #[must_use]
    pub fn list_buttons(self) -> &'static [PromptCardButton] {
        match self {
            PromptCardKind::FileUploadQuestion => {
                &[PromptCardButton::Upload, PromptCardButton::PasteText]
            }
            PromptCardKind::FileUploadProgress => &[PromptCardButton::Stop],
            PromptCardKind::SendEnterQuestion => {
                &[PromptCardButton::SendEnter, PromptCardButton::Cancel]
            }
            PromptCardKind::SendPasteQuestion => {
                &[PromptCardButton::SendPaste, PromptCardButton::Cancel]
            }
        }
    }
}

/// Where the card and its parts sit on the viewer's screen. Every rect counts
/// screen cells from the viewer's top-left cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptCardLayout {
    /// The card's whole box, its border ring included.
    pub card_rect: Rect,
    /// The cells the card's text takes, one row for each of `text_rows`.
    pub text_rect: Rect,
    /// The rows of the card's text, top first. A row wider than `text_rect`
    /// is cut.
    pub text_rows: Vec<String>,
    /// Whether the text wraps to more rows than the card holds. The last row
    /// then ends in `…`.
    pub has_more_text_rows: bool,
    /// Each button with its cells, left to right, then top to bottom.
    pub button_rects: Vec<(PromptCardButton, Rect)>,
}

impl PromptCardLayout {
    /// The button at `screen_point`, or `None` off every button.
    #[must_use]
    pub fn find_button_at(&self, screen_point: Point) -> Option<PromptCardButton> {
        self.button_rects
            .iter()
            .find(|(_, button_rect)| button_rect.is_point_inside(screen_point))
            .map(|(card_button, _)| *card_button)
    }
}

/// The layout of `prompt_card` over `pane_area`, the screen cells of the
/// pane area.
///
/// The card sits on the last rows of the pane area, centered across it, with
/// its border ring and one blank column on each side inside it.
///
/// - A pane area wide enough for the whole text, 2 blank columns and the
///   buttons side by side gives a card of 3 rows.
/// - Else the text wraps ([`wrap_text_rows`]) to as many rows as it needs, in
///   a card as wide as the pane area at most, with the buttons under it. A
///   button that does not fit after the one before it takes the next row.
/// - A pane area with too few rows for every text row keeps the rows that fit,
///   and the last one ends in `…`.
/// - A pane area with too few rows for one text row over the button rows gives
///   the 3-row card, with its one text row cut.
///
/// `None` when the pane area has fewer than 3 rows, is narrower than the
/// widest button and 4 columns, or has room for neither form.
///
/// Example: the card `The paste has 3 lines. Send it to the pane?` with
/// `[Send paste]` and `[Cancel]` over a 40x10 pane area at `(0, 1)` is 40
/// columns wide and 5 rows tall at `(0, 6)`: 2 text rows of 36 columns at
/// `(2, 7)`, and both buttons on row `9`.
#[must_use]
pub fn find_prompt_card_layout(
    prompt_card: &PromptCard,
    pane_area: RatatuiRect,
) -> Option<PromptCardLayout> {
    let card_buttons = prompt_card.card_kind.list_buttons();
    let widest_button_column_count = card_buttons
        .iter()
        .map(|card_button| button_text_column_count(*card_button))
        .max()
        .unwrap_or(0);
    if pane_area.height < CARD_ROW_COUNT || pane_area.width < 4 + widest_button_column_count {
        return None;
    }
    let buttons_column_count: u16 = card_buttons
        .iter()
        .map(|card_button| button_text_column_count(*card_button))
        .sum::<u16>()
        + CARD_GAP_COLUMN_COUNT * (card_buttons.len() as u16 - 1);
    let text_width = get_text_width(&prompt_card.card_text);
    let beside_column_count =
        (4 + CARD_GAP_COLUMN_COUNT + buttons_column_count).saturating_add(text_width.max(1));

    if beside_column_count > pane_area.width {
        let content_column_count = text_width
            .max(buttons_column_count)
            .min(pane_area.width - 4);
        let button_offsets = list_button_offsets(card_buttons, content_column_count);
        let button_row_count = button_offsets.last().map_or(0, |(_, row)| row + 1);
        let max_text_row_count = pane_area.height.saturating_sub(2 + button_row_count);
        if max_text_row_count > 0 {
            let mut text_rows = wrap_text_rows(&prompt_card.card_text, content_column_count);
            let has_more_text_rows = text_rows.len() > usize::from(max_text_row_count);
            text_rows.truncate(usize::from(max_text_row_count));
            return Some(build_card_layout(
                pane_area,
                content_column_count,
                text_rows,
                has_more_text_rows,
                card_buttons,
                &button_offsets,
            ));
        }
    }

    // The buttons beside one row of text, which is cut where the pane area
    // is too narrow for it.
    let least_column_count = 4 + CARD_GAP_COLUMN_COUNT + buttons_column_count + 1;
    if pane_area.width < least_column_count {
        return None;
    }
    let card_column_count = beside_column_count.min(pane_area.width);
    let text_column_count = card_column_count - (4 + CARD_GAP_COLUMN_COUNT + buttons_column_count);
    let card_rect = build_card_rect(pane_area, card_column_count, CARD_ROW_COUNT);
    let text_rect = build_row_rect(
        card_rect.origin.column + 2,
        card_rect.origin.row + 1,
        text_column_count,
    );
    let mut button_column = text_rect.origin.column + text_column_count + CARD_GAP_COLUMN_COUNT;
    let button_rects = card_buttons
        .iter()
        .map(|card_button| {
            let column_count = button_text_column_count(*card_button);
            let button_rect = build_row_rect(button_column, text_rect.origin.row, column_count);
            button_column += column_count + CARD_GAP_COLUMN_COUNT;
            (*card_button, button_rect)
        })
        .collect();
    Some(PromptCardLayout {
        card_rect,
        text_rect,
        text_rows: vec![prompt_card.card_text.to_string()],
        has_more_text_rows: false,
        button_rects,
    })
}

/// The column and row of each of `card_buttons` in rows `column_count` cells
/// wide, counted from the first button.
fn list_button_offsets(card_buttons: &[PromptCardButton], column_count: u16) -> Vec<(u16, u16)> {
    let (mut column, mut row) = (0, 0);
    card_buttons
        .iter()
        .map(|card_button| {
            let button_column_count = button_text_column_count(*card_button);
            if column > 0 && column + button_column_count > column_count {
                column = 0;
                row += 1;
            }
            let offset = (column, row);
            column += button_column_count + CARD_GAP_COLUMN_COUNT;
            offset
        })
        .collect()
}

/// The card with `text_rows` over its buttons at `button_offsets`.
fn build_card_layout(
    pane_area: RatatuiRect,
    content_column_count: u16,
    text_rows: Vec<String>,
    has_more_text_rows: bool,
    card_buttons: &[PromptCardButton],
    button_offsets: &[(u16, u16)],
) -> PromptCardLayout {
    let text_row_count = text_rows.len() as u16;
    let button_row_count = button_offsets.last().map_or(0, |(_, row)| row + 1);
    let card_rect = build_card_rect(
        pane_area,
        content_column_count + 4,
        text_row_count + button_row_count + 2,
    );
    let text_rect = Rect::from_origin_and_size(
        Point {
            column: card_rect.origin.column + 2,
            row: card_rect.origin.row + 1,
        },
        Size {
            column_count: content_column_count,
            row_count: text_row_count,
        },
    );
    let button_rects = card_buttons
        .iter()
        .zip(button_offsets)
        .map(|(card_button, (column, row))| {
            let button_rect = build_row_rect(
                text_rect.origin.column + column,
                text_rect.origin.row + text_row_count + row,
                button_text_column_count(*card_button),
            );
            (*card_button, button_rect)
        })
        .collect();
    PromptCardLayout {
        card_rect,
        text_rect,
        text_rows,
        has_more_text_rows,
        button_rects,
    }
}

/// The box of the given size on the last rows of `pane_area`, centered.
fn build_card_rect(pane_area: RatatuiRect, column_count: u16, row_count: u16) -> Rect {
    Rect::from_origin_and_size(
        Point {
            column: pane_area.x + (pane_area.width - column_count) / 2,
            row: pane_area.y + pane_area.height - row_count,
        },
        Size {
            column_count,
            row_count,
        },
    )
}

/// The cells `card_button`'s text takes: each button text is ASCII, one cell a
/// character.
fn button_text_column_count(card_button: PromptCardButton) -> u16 {
    card_button.get_button_text().len() as u16
}

#[cfg(test)]
mod tests;
