//! The viewer's prompt card, drawn over the panes at the bottom of the
//! pane area.

use ratatui::buffer::Buffer;
use ratatui::style::Style;

use crate::floating_chrome::{
    FILE_UPLOAD_PROGRESS_FRAME_KEYS, FILE_UPLOAD_QUESTION_FRAME_KEYS,
    SEND_ENTER_QUESTION_FRAME_KEYS,
};
use crate::notification::build_row_rect;
use crate::prompt_card::{PromptCard, PromptCardKind, PromptCardLayout};
use crate::snapshot::KeymapHints;
use crate::theme::Theme;

use super::floating::{draw_frame_keys, draw_frame_ring, write_frame_label};
use super::style::{
    compute_focused_border_style, compute_hover_border_style, compute_key_cap_style,
};
use super::{
    place_screen_rect, write_text_clipped, write_text_ending_in_ellipsis, write_text_fitted,
    DrawnRows,
};

/// Draw the card `prompt_card` at `card_layout` over every cell drawn
/// before it, in this order:
///
/// 1. Blanks the box and draws its border ring ([`draw_frame_ring`]) in the
///    focused border style, with the card's title on the top border and its
///    keys on the bottom border ([`draw_frame_keys`]).
/// 2. Writes the layout's text rows in the text cells
///    ([`write_text_fitted`]): a row wider than the cells ends in `…`, and so
///    does the last row while the card holds fewer rows than the text takes.
/// 3. Writes each button's text in its cells, in the key cap style, or in the
///    hover style for the button the pointer is over.
///
/// Every step runs only over the rows `drawn_rows` draws. A card on no drawn
/// row is not drawn.
///
/// Example: a 32-column progress card reads `╭──────────────────────────────╮`,
/// `│ Uploading a.png to desk · 4% [Stop] │` (cut to its width) and
/// `╰──────────────────────────────╯`.
pub(super) fn draw_prompt_card(
    card_layout: &PromptCardLayout,
    prompt_card: &PromptCard,
    keymap_hints: &KeymapHints,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let card_area = place_screen_rect(card_layout.card_rect);
    if !drawn_rows.is_area_drawn(card_area) {
        return;
    }
    let frame_style = compute_focused_border_style(theme);
    draw_frame_ring(
        card_area,
        frame_style,
        theme.border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
    let (title_text, frame_keys) = match prompt_card.card_kind {
        PromptCardKind::FileUploadQuestion => ("Upload files", FILE_UPLOAD_QUESTION_FRAME_KEYS),
        PromptCardKind::FileUploadProgress => ("Uploading", FILE_UPLOAD_PROGRESS_FRAME_KEYS),
        PromptCardKind::SendEnterQuestion => ("Enter was held", SEND_ENTER_QUESTION_FRAME_KEYS),
        PromptCardKind::SendPasteQuestion => ("Paste was held", SEND_ENTER_QUESTION_FRAME_KEYS),
    };
    let title_column_count = card_area.width.saturating_sub(4);
    if title_column_count > 0 && drawn_rows.is_row_drawn(card_area.y) {
        write_frame_label(
            screen_buffer,
            build_row_rect(card_area.x + 2, card_area.y, title_column_count),
            title_text,
            frame_style,
        );
    }
    draw_frame_keys(
        card_area,
        frame_keys,
        keymap_hints,
        None,
        frame_style,
        drawn_rows,
        screen_buffer,
    );
    let text_rect = card_layout.text_rect;
    for (text_row_index, text_row) in card_layout.text_rows.iter().enumerate() {
        let screen_row = text_rect.origin.row + text_row_index as u16;
        if !drawn_rows.is_row_drawn(screen_row) {
            continue;
        }
        let row_rect = build_row_rect(
            text_rect.origin.column,
            screen_row,
            text_rect.size.column_count,
        );
        let is_cut_row =
            card_layout.has_more_text_rows && text_row_index + 1 == card_layout.text_rows.len();
        if is_cut_row {
            write_text_ending_in_ellipsis(screen_buffer, row_rect, text_row, Style::default());
        } else {
            write_text_fitted(screen_buffer, row_rect, text_row, Style::default());
        }
    }
    for (card_button, button_rect) in &card_layout.button_rects {
        if !drawn_rows.is_row_drawn(button_rect.origin.row) {
            continue;
        }
        let button_style = if prompt_card.hovered_button == Some(*card_button) {
            compute_hover_border_style(theme)
        } else {
            compute_key_cap_style(theme)
        };
        write_text_clipped(
            screen_buffer,
            *button_rect,
            card_button.get_button_text(),
            button_style,
        );
    }
}
