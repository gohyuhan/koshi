//! The viewer's file upload card: the question card that a paste of files
//! opens, and the progress card that an upload shows. The attachment sets the
//! card and its text ([`Client::set_file_upload_card`]); this module answers
//! the mouse events the card takes.
//!
//! The card is this viewer's alone. While it shows, the session hears only
//! that this viewer keeps its keys in a local input mode
//! (`SetViewerLocalInputMode`), and the card's mode owns the keyboard, also with
//! no link to the session.

use koshi_core::display_width::compute_text_display_width;
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind};
use koshi_renderer::file_upload_card::{FileUploadCard, FileUploadCardButton, FileUploadCardKind};
use koshi_renderer::snapshot::MouseFrame;
use koshi_renderer::{resolve_hit_region, HitRegion};

use crate::{Client, FileUploadAction, PlacementInputAction};

#[cfg(test)]
mod tests;

/// The file upload card a viewer shows: which card, and the text it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileUploadCardState {
    /// The question card or the progress card.
    pub(crate) card_kind: FileUploadCardKind,
    /// The text on the card's text row, such as
    /// `Uploading shot.png to desk · 45% · 2.1 MB/s`.
    pub(crate) card_text: String,
}

impl Client {
    /// Show the card `card_kind` reading `card_text`. A card that was not shown
    /// before drops an open key sequence and every gesture a held button
    /// drives ([`end_held_mouse_gestures`](Self::end_held_mouse_gestures)); a card
    /// that was shown keeps them.
    pub(crate) fn set_file_upload_card(
        &mut self,
        card_kind: FileUploadCardKind,
        card_text: String,
    ) {
        if self.file_upload_card.is_none() {
            self.end_held_mouse_gestures();
            self.pending_key_sequence = None;
        }
        self.file_upload_card = Some(FileUploadCardState {
            card_kind,
            card_text,
        });
    }

    /// Take the card down and drop an open key sequence, and return `true`.
    /// Returns `false`, changing nothing, while no card shows.
    pub(crate) fn clear_file_upload_card(&mut self) -> bool {
        if self.file_upload_card.take().is_none() {
            return false;
        }
        self.pending_key_sequence = None;
        true
    }

    /// The card's text, or `None` while no card shows.
    #[must_use]
    pub(crate) fn get_file_upload_card_text(&self) -> Option<&str> {
        self.file_upload_card
            .as_ref()
            .map(|file_upload_card| file_upload_card.card_text.as_str())
    }

    /// The keymap mode of the card that shows: `FileUploadQuestion` for the
    /// question card, `FileUploadProgress` for the progress card, `None`
    /// while no card shows.
    #[must_use]
    pub(crate) fn find_file_upload_card_mode(&self) -> Option<LockMode> {
        self.file_upload_card
            .as_ref()
            .map(|file_upload_card| match file_upload_card.card_kind {
                FileUploadCardKind::Question => LockMode::FileUploadQuestion,
                FileUploadCardKind::Progress => LockMode::FileUploadProgress,
            })
    }

    /// The card a frame draws: its kind, the columns its text takes, and the
    /// button the pointer is over. `None` while no card shows.
    #[must_use]
    pub(crate) fn find_shown_file_upload_card(&self) -> Option<FileUploadCard> {
        let file_upload_card = self.file_upload_card.as_ref()?;
        Some(FileUploadCard {
            card_kind: file_upload_card.card_kind,
            text_column_count: u16::try_from(compute_text_display_width(
                &file_upload_card.card_text,
            ))
            .unwrap_or(u16::MAX),
            hovered_button: self.pointer_hover.hovered_file_upload_card_button,
        })
    }

    /// Answer `mouse_input` against `mouse_frame`, the frame this viewer last
    /// painted, drawn with the card this viewer shows. Returns `None` while no
    /// card shows, and the event then takes the next mouse path.
    ///
    /// While a card shows, a left press on one of its buttons returns the
    /// button's action: `[Upload]` gives
    /// [`FileUploadAction::UploadPastedFiles`], `[Paste the text]` gives
    /// [`FileUploadAction::PastePastedText`], and `[Stop]` gives
    /// [`FileUploadAction::StopFileUpload`]. Every other event, on the card or
    /// off it, returns [`PlacementInputAction::Consumed`]: no pane and no
    /// chrome gets it.
    pub(crate) fn handle_file_upload_card_mouse(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
    ) -> Option<PlacementInputAction> {
        self.file_upload_card.as_ref()?;
        if mouse_input.mouse_kind != MouseKind::Press(MouseButton::Left) {
            return Some(PlacementInputAction::Consumed);
        }
        let frame_layout = self.build_frame_layout_with_current_chrome(mouse_frame);
        let HitRegion::FileUploadCardButton { card_button } =
            resolve_hit_region(frame_layout, mouse_input.position)
        else {
            return Some(PlacementInputAction::Consumed);
        };
        let file_upload_action = match card_button {
            FileUploadCardButton::Upload => FileUploadAction::UploadPastedFiles,
            FileUploadCardButton::PasteText => FileUploadAction::PastePastedText,
            FileUploadCardButton::Stop => FileUploadAction::StopFileUpload,
        };
        Some(PlacementInputAction::FileUpload { file_upload_action })
    }
}
