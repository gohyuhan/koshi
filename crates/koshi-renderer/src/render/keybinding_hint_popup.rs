//! The viewer's keybinding hint popup, drawn over every other surface.

use ratatui::buffer::Buffer;
use ratatui::style::Style;

use crate::keybinding_hint_popup::{
    KeybindingHintPopupContent, KeybindingHintPopupLayout, KeybindingHintPopupRow,
    KEYBINDING_HINT_POPUP_TITLE_TEXT, KEY_LABEL_GAP_COLUMN_COUNT,
};
use crate::notification::build_row_rect;
use crate::snapshot::KeybindingHintPopup;
use crate::theme::Theme;

use super::floating::draw_floating_frame;
use super::style::{
    compute_focused_border_style, compute_hover_border_style, compute_popup_section_title_style,
};
use super::{get_text_width, place_screen_rect, write_text_clipped, write_text_fitted, DrawnRows};

/// Draw the popup at `popup_layout` over every cell drawn before it, in this
/// order:
///
/// 1. Draws the floating chrome ([`draw_floating_frame`]) in the focused border
///    style, and writes `Keybindings` in the title cells.
/// 2. Writes the content rows from `keybinding_hint_popup.first_shown_row_index`,
///    one per body row, one blank column in from each side of the body: a
///    section title in the section title style, and a binding's key text in
///    the hover border style with its label two cells after the key column
///    (`popup_content.key_column_count`) in the default style. Text wider than
///    its cells ends in `…`. A body too narrow for any label cell shows the
///    keys alone.
/// 3. While the content holds more rows than the body, writes the rows shown
///    and the row count, ` 21–43 of 140 `, on the bottom border, ending two
///    cells before its right corner, when that text fits between the corners.
///
/// Every step runs only over the rows `drawn_rows` draws. A popup on no drawn
/// row is not drawn.
///
/// Example: a body 30 columns wide with key column 6 reads
/// `│ Normal (current)           │` and `│ Ctrl+p  PANE               │`.
pub(super) fn draw_keybinding_hint_popup(
    popup_layout: &KeybindingHintPopupLayout,
    popup_content: &KeybindingHintPopupContent,
    keybinding_hint_popup: KeybindingHintPopup,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let popup_area = place_screen_rect(popup_layout.popup_rect);
    if !drawn_rows.is_area_drawn(popup_area) {
        return;
    }
    let frame_style = compute_focused_border_style(theme);
    draw_floating_frame(popup_area, frame_style, drawn_rows, screen_buffer);
    if let Some(title_rect) = popup_layout.title_rect {
        if drawn_rows.is_row_drawn(title_rect.origin.row) {
            write_text_fitted(
                screen_buffer,
                title_rect,
                KEYBINDING_HINT_POPUP_TITLE_TEXT,
                frame_style,
            );
        }
    }

    let body_rect = popup_layout.body_rect;
    let text_start_column = body_rect.origin.column + 1;
    let text_column_count = body_rect.size.column_count.saturating_sub(2);
    let key_column_count = popup_content.key_column_count.min(text_column_count);
    let label_column_offset = popup_content.key_column_count + KEY_LABEL_GAP_COLUMN_COUNT;
    let body_row_count = usize::from(body_rect.size.row_count);
    let shown_rows = popup_content
        .rows
        .iter()
        .skip(keybinding_hint_popup.first_shown_row_index)
        .take(body_row_count);
    for (body_row_index, popup_row) in (0u16..).zip(shown_rows) {
        let screen_row = body_rect.origin.row + body_row_index;
        if !drawn_rows.is_row_drawn(screen_row) {
            continue;
        }
        match popup_row {
            KeybindingHintPopupRow::SectionTitle { title_text } => write_text_fitted(
                screen_buffer,
                build_row_rect(text_start_column, screen_row, text_column_count),
                title_text,
                compute_popup_section_title_style(theme),
            ),
            KeybindingHintPopupRow::Binding {
                key_text,
                action_label,
            } => {
                write_text_fitted(
                    screen_buffer,
                    build_row_rect(text_start_column, screen_row, key_column_count),
                    key_text,
                    compute_hover_border_style(theme),
                );
                if text_column_count > label_column_offset {
                    write_text_fitted(
                        screen_buffer,
                        build_row_rect(
                            text_start_column + label_column_offset,
                            screen_row,
                            text_column_count - label_column_offset,
                        ),
                        action_label,
                        Style::default(),
                    );
                }
            }
            KeybindingHintPopupRow::Blank => {}
        }
    }

    let row_count = popup_content.rows.len();
    let bottom_row = popup_area.bottom().saturating_sub(1);
    if row_count <= body_row_count || !drawn_rows.is_row_drawn(bottom_row) {
        return;
    }
    let first_shown_row_number = keybinding_hint_popup.first_shown_row_index + 1;
    let last_shown_row_number =
        (keybinding_hint_popup.first_shown_row_index + body_row_count).min(row_count);
    let position_text =
        format!(" {first_shown_row_number}–{last_shown_row_number} of {row_count} ");
    let position_column_count = get_text_width(&position_text);
    let position_end_column = popup_area.right().saturating_sub(2);
    let Some(position_start_column) = position_end_column.checked_sub(position_column_count) else {
        return;
    };
    if position_start_column > popup_area.x {
        write_text_clipped(
            screen_buffer,
            build_row_rect(position_start_column, bottom_row, position_column_count),
            &position_text,
            frame_style,
        );
    }
}

#[cfg(test)]
mod tests;
