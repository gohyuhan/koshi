//! The file upload card: the question card a paste of files can open, and the
//! progress card an upload shows, drawn at the bottom of the pane area. This
//! module places the card and its buttons; [`crate::render_frame`] draws it.

use ratatui::layout::Rect as RatatuiRect;

use koshi_core::geometry::{Point, Rect, Size};

/// The question card's button that uploads the pasted files.
pub const UPLOAD_BUTTON_TEXT: &str = "[Upload]";

/// The question card's button that pastes the text as it was pasted.
pub const PASTE_TEXT_BUTTON_TEXT: &str = "[Paste the text]";

/// The progress card's button that stops the upload.
pub const STOP_BUTTON_TEXT: &str = "[Stop]";

/// The blank cells between the card's text and its first button, and between
/// two buttons.
const CARD_GAP_COLUMN_COUNT: u16 = 2;

/// The rows the card takes: its top border, its one text row, its bottom
/// border.
const CARD_ROW_COUNT: u16 = 3;

/// Which file upload card a viewer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileUploadCardKind {
    /// The question card, with [`UPLOAD_BUTTON_TEXT`] and
    /// [`PASTE_TEXT_BUTTON_TEXT`].
    Question,
    /// The progress card, with [`STOP_BUTTON_TEXT`].
    Progress,
}

/// One button of a file upload card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileUploadCardButton {
    /// [`UPLOAD_BUTTON_TEXT`]: runs `core:upload-pasted-files`.
    Upload,
    /// [`PASTE_TEXT_BUTTON_TEXT`]: runs `core:paste-pasted-text`.
    PasteText,
    /// [`STOP_BUTTON_TEXT`]: runs `core:stop-file-upload`.
    Stop,
}

impl FileUploadCardButton {
    /// The text the button shows.
    #[must_use]
    pub fn get_button_text(self) -> &'static str {
        match self {
            FileUploadCardButton::Upload => UPLOAD_BUTTON_TEXT,
            FileUploadCardButton::PasteText => PASTE_TEXT_BUTTON_TEXT,
            FileUploadCardButton::Stop => STOP_BUTTON_TEXT,
        }
    }
}

/// The file upload card one frame draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileUploadCard {
    /// Which card it is.
    pub card_kind: FileUploadCardKind,
    /// The cells the card's text takes when drawn whole.
    pub text_column_count: u16,
    /// The button the viewer's pointer is over, drawn in the hover style.
    pub hovered_button: Option<FileUploadCardButton>,
}

impl FileUploadCardKind {
    /// The card's buttons, left to right: [`FileUploadCardButton::Upload`] and
    /// [`FileUploadCardButton::PasteText`] on the question card,
    /// [`FileUploadCardButton::Stop`] on the progress card.
    #[must_use]
    pub fn list_buttons(self) -> &'static [FileUploadCardButton] {
        match self {
            FileUploadCardKind::Question => &[
                FileUploadCardButton::Upload,
                FileUploadCardButton::PasteText,
            ],
            FileUploadCardKind::Progress => &[FileUploadCardButton::Stop],
        }
    }
}

/// Where the card and its parts sit on the viewer's screen. Every rect counts
/// screen cells from the viewer's top-left cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUploadCardLayout {
    /// The card's whole box, its border ring included.
    pub card_rect: Rect,
    /// The cells of the text row the text may take, one row tall.
    pub text_rect: Rect,
    /// Each button with its cells, left to right.
    pub button_rects: Vec<(FileUploadCardButton, Rect)>,
}

impl FileUploadCardLayout {
    /// The button at `screen_point`, or `None` off every button.
    #[must_use]
    pub fn find_button_at(&self, screen_point: Point) -> Option<FileUploadCardButton> {
        self.button_rects
            .iter()
            .find(|(_, button_rect)| button_rect.is_point_inside(screen_point))
            .map(|(card_button, _)| *card_button)
    }
}

/// The layout of `file_upload_card` over `pane_area`, the screen cells of the
/// pane area.
///
/// The card is 3 rows tall and sits on the last 3 rows of the pane area,
/// centered across it. Inside the border ring, one blank column on each side
/// frames the text row: the text, 2 blank columns, then each button with 2
/// blank columns between buttons. The card is as wide as that row needs for
/// the whole text, and no wider than the pane area. A narrower card cuts the
/// text. `None` when the pane area has fewer than 3 rows, or too few columns
/// for the border, the padding, one cell of text and the buttons.
///
/// Example: a progress card with 20 columns of text over an 80x24 pane area at
/// `(0, 1)` is 32 columns wide at `(24, 22)`: text at `(26, 23)`, 20 wide, and
/// `[Stop]` at `(48, 23)`.
#[must_use]
pub fn find_file_upload_card_layout(
    file_upload_card: FileUploadCard,
    pane_area: RatatuiRect,
) -> Option<FileUploadCardLayout> {
    let card_buttons = file_upload_card.card_kind.list_buttons();
    let buttons_column_count: u16 = card_buttons
        .iter()
        .map(|card_button| button_text_column_count(*card_button))
        .sum::<u16>()
        + CARD_GAP_COLUMN_COUNT * (card_buttons.len() as u16 - 1);
    let frame_column_count = 4 + CARD_GAP_COLUMN_COUNT + buttons_column_count;
    let least_card_column_count = frame_column_count + 1;
    if pane_area.height < CARD_ROW_COUNT || pane_area.width < least_card_column_count {
        return None;
    }
    let card_column_count = frame_column_count
        .saturating_add(file_upload_card.text_column_count)
        .clamp(least_card_column_count, pane_area.width);
    let card_rect = Rect::from_origin_and_size(
        Point {
            column: pane_area.x + (pane_area.width - card_column_count) / 2,
            row: pane_area.y + pane_area.height - CARD_ROW_COUNT,
        },
        Size {
            column_count: card_column_count,
            row_count: CARD_ROW_COUNT,
        },
    );
    let text_row = card_rect.origin.row + 1;
    let text_rect = Rect::from_origin_and_size(
        Point {
            column: card_rect.origin.column + 2,
            row: text_row,
        },
        Size {
            column_count: card_column_count - frame_column_count,
            row_count: 1,
        },
    );
    let mut button_column =
        text_rect.origin.column + text_rect.size.column_count + CARD_GAP_COLUMN_COUNT;
    let mut button_rects = Vec::with_capacity(card_buttons.len());
    for card_button in card_buttons {
        let button_column_count = button_text_column_count(*card_button);
        button_rects.push((
            *card_button,
            Rect::from_origin_and_size(
                Point {
                    column: button_column,
                    row: text_row,
                },
                Size {
                    column_count: button_column_count,
                    row_count: 1,
                },
            ),
        ));
        button_column += button_column_count + CARD_GAP_COLUMN_COUNT;
    }
    Some(FileUploadCardLayout {
        card_rect,
        text_rect,
        button_rects,
    })
}

/// The cells `card_button`'s text takes: each button text is ASCII, one cell a
/// character.
fn button_text_column_count(card_button: FileUploadCardButton) -> u16 {
    card_button.get_button_text().len() as u16
}

#[cfg(test)]
mod tests;
