//! The prompt card, drawn at the bottom of the pane area: the question a paste
//! of files can open, the progress of an upload, and the question before an
//! Enter goes to a pane after typed input was lost. This module places the card
//! and its buttons; [`crate::render_frame`] draws it.

use ratatui::layout::Rect as RatatuiRect;

use koshi_core::geometry::{Point, Rect, Size};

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

/// The rows of a card with its buttons under its text.
const STACKED_CARD_ROW_COUNT: u16 = 4;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptCard {
    /// Which card it is.
    pub card_kind: PromptCardKind,
    /// The cells the card's text takes when drawn whole.
    pub text_column_count: u16,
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
    /// The cells of the text row the text may take, one row tall.
    pub text_rect: Rect,
    /// Each button with its cells, left to right.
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
/// its border ring and one blank column on each side inside it. It is as wide
/// as its content needs, and no wider than the pane area.
///
/// - The card is 3 rows tall and holds one row: the text, 2 blank columns,
///   then each button with 2 blank columns between buttons.
/// - A pane area too narrow for that row with the whole text, and at least 4
///   rows tall, gives a card of 4 rows: the text, then the buttons under it.
///
/// A card too narrow for its text cuts the text. `None` when the pane area has
/// fewer than 3 rows, or too few columns for the border, the padding and the
/// buttons with one cell of text.
///
/// Example: a progress card with 20 columns of text over an 80x24 pane area at
/// `(0, 1)` is 32 columns wide at `(24, 22)`: text at `(26, 23)`, 20 wide, and
/// `[Stop]` at `(48, 23)`. Over a 20x10 pane area at `(0, 1)` it is 20 columns
/// wide at `(0, 7)`: text at `(2, 8)`, 16 wide, and `[Stop]` at `(2, 9)`.
#[must_use]
pub fn find_prompt_card_layout(
    prompt_card: PromptCard,
    pane_area: RatatuiRect,
) -> Option<PromptCardLayout> {
    let card_buttons = prompt_card.card_kind.list_buttons();
    let buttons_column_count: u16 = card_buttons
        .iter()
        .map(|card_button| button_text_column_count(*card_button))
        .sum::<u16>()
        + CARD_GAP_COLUMN_COUNT * (card_buttons.len() as u16 - 1);
    let frame_column_count = 4 + CARD_GAP_COLUMN_COUNT + buttons_column_count;
    let row_column_count = frame_column_count.saturating_add(prompt_card.text_column_count);
    let is_stacked = row_column_count > pane_area.width
        && pane_area.height >= STACKED_CARD_ROW_COUNT
        && pane_area.width >= 4 + buttons_column_count;
    let least_card_column_count = if is_stacked {
        4 + buttons_column_count
    } else {
        frame_column_count + 1
    };
    if pane_area.height < CARD_ROW_COUNT || pane_area.width < least_card_column_count {
        return None;
    }
    let (card_column_count, card_row_count) = if is_stacked {
        let content_column_count = prompt_card.text_column_count.max(buttons_column_count);
        (
            content_column_count.saturating_add(4).min(pane_area.width),
            STACKED_CARD_ROW_COUNT,
        )
    } else {
        (
            row_column_count.clamp(least_card_column_count, pane_area.width),
            CARD_ROW_COUNT,
        )
    };
    let card_rect = Rect::from_origin_and_size(
        Point {
            column: pane_area.x + (pane_area.width - card_column_count) / 2,
            row: pane_area.y + pane_area.height - card_row_count,
        },
        Size {
            column_count: card_column_count,
            row_count: card_row_count,
        },
    );
    let text_column_count = if is_stacked {
        card_column_count - 4
    } else {
        card_column_count - frame_column_count
    };
    let text_rect = Rect::from_origin_and_size(
        Point {
            column: card_rect.origin.column + 2,
            row: card_rect.origin.row + 1,
        },
        Size {
            column_count: text_column_count,
            row_count: 1,
        },
    );
    let (mut button_column, button_row) = if is_stacked {
        (text_rect.origin.column, text_rect.origin.row + 1)
    } else {
        (
            text_rect.origin.column + text_rect.size.column_count + CARD_GAP_COLUMN_COUNT,
            text_rect.origin.row,
        )
    };
    let mut button_rects = Vec::with_capacity(card_buttons.len());
    for card_button in card_buttons {
        let button_column_count = button_text_column_count(*card_button);
        button_rects.push((
            *card_button,
            Rect::from_origin_and_size(
                Point {
                    column: button_column,
                    row: button_row,
                },
                Size {
                    column_count: button_column_count,
                    row_count: 1,
                },
            ),
        ));
        button_column += button_column_count + CARD_GAP_COLUMN_COUNT;
    }
    Some(PromptCardLayout {
        card_rect,
        text_rect,
        button_rects,
    })
}

/// The cells `card_button`'s text takes: each button text is ASCII, one cell a
/// character.
fn button_text_column_count(card_button: PromptCardButton) -> u16 {
    card_button.get_button_text().len() as u16
}

#[cfg(test)]
mod tests;
