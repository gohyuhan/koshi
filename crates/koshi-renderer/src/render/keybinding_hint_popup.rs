//! The viewer's keybinding hint popup, drawn over every other surface.

use ratatui::buffer::Buffer;
use ratatui::style::Style;

use crate::keybinding_hint_popup::{
    KeybindingHintPopupContent, KeybindingHintPopupLayout, KeybindingHintPopupRow,
    BINDING_COLUMN_GAP_COLUMN_COUNT, KEYBINDING_HINT_POPUP_TITLE_TEXT, KEY_LABEL_GAP_COLUMN_COUNT,
    MODE_HEADING_PADDING_COLUMN_COUNT,
};
use crate::notification::build_row_rect;
use crate::snapshot::KeybindingHintPopup;
use crate::theme::Theme;

use super::floating::draw_floating_frame;
use super::style::{
    compute_focused_border_style, compute_popup_key_cap_style, compute_popup_mode_heading_style,
    compute_popup_prefix_style,
};
use super::{get_text_width, place_screen_rect, write_text_clipped, write_text_fitted, DrawnRows};

/// The cells a key cap spends around its keys: one blank cell on each side,
/// inside its colored block.
const KEY_CAP_PADDING_COLUMN_COUNT: u16 = 2;

/// Draw the popup at `popup_layout` over every cell drawn before it, in this
/// order:
///
/// 1. Draws the floating chrome ([`draw_floating_frame`]) in the focused border
///    style, and writes `Keybindings` in the title cells.
/// 2. Writes the content rows from `keybinding_hint_popup.first_shown_row_index`,
///    one per body row, each cut to the body's columns:
///    - a mode heading as ` <heading> ` from the body's first column, in the
///      mode heading style of the current mode or of another mode;
///    - a prefix heading from one blank column in, in the prefix style;
///    - each binding of a binding row in its column: the binding's first cell
///      sits one blank column in, plus the binding width and three cells per
///      binding before it. Its keys sit in a key cap, ` <keys> `, that starts
///      one cell left of that first cell. Its label starts two cells after the
///      key column, in the prefix style when a key of the binding opens
///      longer bindings and in the default style otherwise.
///
///    Text wider than its cells ends in `…`.
/// 3. While the content holds more rows than the body, writes the rows shown
///    and the row count, ` 21–43 of 140 `, on the bottom border, ending two
///    cells before its right corner, when that text fits between the corners.
///
/// Every step runs only over the rows `drawn_rows` draws. A popup on no drawn
/// row is not drawn.
///
/// Example: a body 30 columns wide reads `│ Normal (current)            │`,
/// with ` Normal (current) ` on the mode heading block, and
/// `│ Ctrl+p  PANE                 │`, with ` Ctrl+p ` on the key cap.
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
    let body_start_column = body_rect.origin.column;
    let body_end_column = body_start_column + body_rect.size.column_count;
    let text_start_column = body_start_column + 1;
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
        let mut write_body_text = |start_column: u16, column_count: u16, text: &str, style| {
            let shown_column_count = column_count.min(body_end_column.saturating_sub(start_column));
            if shown_column_count > 0 && !text.is_empty() {
                write_text_fitted(
                    screen_buffer,
                    build_row_rect(start_column, screen_row, shown_column_count),
                    text,
                    style,
                );
            }
        };
        match popup_row {
            KeybindingHintPopupRow::ModeHeading {
                heading_text,
                is_current_mode,
            } => write_body_text(
                body_start_column,
                get_text_width(heading_text) + MODE_HEADING_PADDING_COLUMN_COUNT,
                &format!(" {heading_text} "),
                compute_popup_mode_heading_style(theme, *is_current_mode),
            ),
            KeybindingHintPopupRow::PrefixHeading { heading_text } => write_body_text(
                text_start_column,
                body_rect.size.column_count,
                heading_text,
                compute_popup_prefix_style(theme),
            ),
            KeybindingHintPopupRow::Bindings {
                binding_columns,
                binding_cells,
            } => {
                let label_column_offset =
                    binding_columns.key_column_count + KEY_LABEL_GAP_COLUMN_COUNT;
                for (binding_index, binding_cell) in (0u16..).zip(binding_cells) {
                    let binding_start_column =
                        text_start_column.saturating_add(binding_index.saturating_mul(
                            binding_columns.binding_column_count + BINDING_COLUMN_GAP_COLUMN_COUNT,
                        ));
                    let key_text_column_count = get_text_width(&binding_cell.key_text)
                        .min(binding_columns.key_column_count);
                    write_body_text(
                        binding_start_column - 1,
                        key_text_column_count + KEY_CAP_PADDING_COLUMN_COUNT,
                        &format!(" {} ", binding_cell.key_text),
                        compute_popup_key_cap_style(theme),
                    );
                    let label_style = if binding_cell.is_prefix_key {
                        compute_popup_prefix_style(theme)
                    } else {
                        Style::default()
                    };
                    write_body_text(
                        binding_start_column + label_column_offset,
                        binding_columns
                            .binding_column_count
                            .saturating_sub(label_column_offset),
                        &binding_cell.action_label,
                        label_style,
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
