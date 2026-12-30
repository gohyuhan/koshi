//! The viewer's prompt card: the question card that a paste of files opens, the
//! progress card that an upload shows, and the question card before an Enter
//! after lost input. The attachment sets the card and its text
//! ([`Client::set_prompt_card`]); this module answers the mouse events the card
//! takes.
//!
//! The card is this viewer's alone. While a file upload card shows, the session
//! hears only that this viewer keeps its keys in a local input mode
//! (`SetViewerLocalInputMode`), and the card's mode owns the keyboard, also with
//! no link to the session. Under the question before an Enter, every key that
//! the card's mode does not bind still goes to the pane.

use koshi_core::display_width::compute_text_display_width;
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind};
use koshi_renderer::prompt_card::{PromptCard, PromptCardButton, PromptCardKind};
use koshi_renderer::snapshot::MouseFrame;
use koshi_renderer::{resolve_hit_region, HitRegion};

use crate::{Client, FileUploadAction, PlacementInputAction};

#[cfg(test)]
mod tests;

/// The prompt card a viewer shows: which card, and the text it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptCardState {
    /// Which card it is.
    pub(crate) card_kind: PromptCardKind,
    /// The text on the card's text row, such as
    /// `Uploading shot.png to desk · 45% · 2.1 MB/s`.
    pub(crate) card_text: String,
}

impl Client {
    /// Show the card `card_kind` reading `card_text`. A card that was not shown
    /// before drops an open key sequence and every gesture a held button
    /// drives ([`end_held_mouse_gestures`](Self::end_held_mouse_gestures)); a card
    /// that was shown keeps them.
    pub(crate) fn set_prompt_card(&mut self, card_kind: PromptCardKind, card_text: String) {
        if self.prompt_card.is_none() {
            self.end_held_mouse_gestures();
            self.pending_key_sequence = None;
        }
        self.prompt_card = Some(PromptCardState {
            card_kind,
            card_text,
        });
    }

    /// Take the card down and drop an open key sequence, and return `true`.
    /// Returns `false`, changing nothing, while no card shows.
    pub(crate) fn clear_prompt_card(&mut self) -> bool {
        if self.prompt_card.take().is_none() {
            return false;
        }
        self.pending_key_sequence = None;
        true
    }

    /// The card's text, or `None` while no card shows.
    #[must_use]
    pub(crate) fn get_prompt_card_text(&self) -> Option<&str> {
        self.prompt_card
            .as_ref()
            .map(|prompt_card| prompt_card.card_text.as_str())
    }

    /// The keymap mode of the card that shows: `FileUploadQuestion` for the
    /// file question card, `FileUploadProgress` for the progress card,
    /// `SendEnterQuestion` for the question before an Enter or a paste, `None`
    /// while no card shows.
    #[must_use]
    pub(crate) fn find_prompt_card_mode(&self) -> Option<LockMode> {
        self.prompt_card
            .as_ref()
            .map(|prompt_card| match prompt_card.card_kind {
                PromptCardKind::FileUploadQuestion => LockMode::FileUploadQuestion,
                PromptCardKind::FileUploadProgress => LockMode::FileUploadProgress,
                PromptCardKind::SendEnterQuestion | PromptCardKind::SendPasteQuestion => {
                    LockMode::SendEnterQuestion
                }
            })
    }

    /// The card a frame draws: its kind, the columns its text takes, and the
    /// button the pointer is over. `None` while no card shows.
    #[must_use]
    pub(crate) fn find_shown_prompt_card(&self) -> Option<PromptCard> {
        let prompt_card = self.prompt_card.as_ref()?;
        Some(PromptCard {
            card_kind: prompt_card.card_kind,
            text_column_count: u16::try_from(compute_text_display_width(&prompt_card.card_text))
                .unwrap_or(u16::MAX),
            hovered_button: self.pointer_hover.hovered_prompt_card_button,
        })
    }

    /// Answer `mouse_input` against `mouse_frame`, the frame this viewer last
    /// painted, drawn with the card this viewer shows. Returns `None` while no
    /// card shows, and the event then takes the next mouse path.
    ///
    /// A left press on one of the card's buttons returns the button's action:
    /// `[Upload]` gives [`FileUploadAction::UploadPastedFiles`],
    /// `[Paste the text]` gives [`FileUploadAction::PastePastedText`], `[Stop]`
    /// gives [`FileUploadAction::StopFileUpload`], and `[Send Enter]`,
    /// `[Send paste]` and `[Cancel]` give
    /// [`PlacementInputAction::AnswerSendEnterQuestion`].
    ///
    /// Every other event returns [`PlacementInputAction::Consumed`]: no pane and
    /// no chrome gets it. Under the question before an Enter, every event off
    /// the card returns `None`.
    pub(crate) fn handle_prompt_card_mouse(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
    ) -> Option<PlacementInputAction> {
        let card_mode = self.find_prompt_card_mode()?;
        let frame_layout = self.build_frame_layout_with_current_chrome(mouse_frame);
        let card_button = match resolve_hit_region(frame_layout, mouse_input.position) {
            HitRegion::PromptCardButton { card_button }
                if mouse_input.mouse_kind == MouseKind::Press(MouseButton::Left) =>
            {
                card_button
            }
            HitRegion::PromptCardButton { .. } | HitRegion::PromptCard => {
                return Some(PlacementInputAction::Consumed);
            }
            _ if card_mode == LockMode::SendEnterQuestion => return None,
            _ => return Some(PlacementInputAction::Consumed),
        };
        let file_upload_action = match card_button {
            PromptCardButton::Upload => FileUploadAction::UploadPastedFiles,
            PromptCardButton::PasteText => FileUploadAction::PastePastedText,
            PromptCardButton::Stop => FileUploadAction::StopFileUpload,
            PromptCardButton::SendEnter | PromptCardButton::SendPaste => {
                return Some(PlacementInputAction::AnswerSendEnterQuestion { should_send: true });
            }
            PromptCardButton::Cancel => {
                return Some(PlacementInputAction::AnswerSendEnterQuestion { should_send: false });
            }
        };
        Some(PlacementInputAction::FileUpload { file_upload_action })
    }
}
