//! The viewer's file upload card, drawn over the panes at the bottom of the
//! pane area.

use ratatui::buffer::Buffer;
use ratatui::style::Style;

use crate::file_upload_card::{FileUploadCard, FileUploadCardLayout};
use crate::theme::Theme;

use super::floating::clear_overlay_area;
use super::style::{
    compute_focused_border_style, compute_hover_border_style, compute_popup_key_cap_style,
};
use super::{
    draw_pane_border, place_screen_rect, write_text_clipped, write_text_fitted, DrawnRows,
};

/// Draw the card `file_upload_card` at `card_layout` over every cell drawn
/// before it, in this order:
///
/// 1. Blanks the box ([`clear_overlay_area`]) and draws its border ring in the
///    focused border style.
/// 2. Writes `card_text` in the text cells ([`write_text_fitted`]): whole when
///    it fits, and ending in `…` when it is wider.
/// 3. Writes each button's text in its cells, in the key cap style, or in the
///    hover style for the button the pointer is over.
///
/// Every step runs only over the rows `drawn_rows` draws. A card on no drawn
/// row is not drawn.
///
/// Example: a 32-column progress card reads `┌──────────────────────────────┐`,
/// `│ Uploading a.png to desk · 4% [Stop] │` (cut to its width) and
/// `└──────────────────────────────┘`.
pub(super) fn draw_file_upload_card(
    card_layout: &FileUploadCardLayout,
    file_upload_card: FileUploadCard,
    card_text: &str,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let card_area = place_screen_rect(card_layout.card_rect);
    if !drawn_rows.is_area_drawn(card_area) {
        return;
    }
    clear_overlay_area(card_area, drawn_rows, screen_buffer);
    draw_pane_border(
        card_area,
        compute_focused_border_style(theme),
        drawn_rows,
        screen_buffer,
    );
    if !drawn_rows.is_row_drawn(card_layout.text_rect.origin.row) {
        return;
    }
    write_text_fitted(
        screen_buffer,
        card_layout.text_rect,
        card_text,
        Style::default(),
    );
    for (card_button, button_rect) in &card_layout.button_rects {
        let button_style = if file_upload_card.hovered_button == Some(*card_button) {
            compute_hover_border_style(theme)
        } else {
            compute_popup_key_cap_style(theme)
        };
        write_text_clipped(
            screen_buffer,
            *button_rect,
            card_button.get_button_text(),
            button_style,
        );
    }
}
