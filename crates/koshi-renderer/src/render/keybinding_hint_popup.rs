//! The viewer's keybinding hint popup, drawn over every other surface.

use ratatui::buffer::Buffer;
use ratatui::style::Style;

use crate::keybinding_hint_popup::{
    KeybindingHintPopupContent, KeybindingHintPopupLayout, KeybindingHintPopupRow,
    CURRENT_MODE_MARK_GAP_COLUMN_COUNT, KEY_LABEL_GAP_COLUMN_COUNT,
};
use crate::notification::build_row_rect;
use crate::snapshot::KeybindingHintPopup;
use crate::theme::Theme;

use super::floating::draw_floating_frame;
use super::style::{
    compute_focused_border_style, compute_popup_current_mode_mark_style,
    compute_popup_heading_path_style, compute_popup_heading_rule_style, compute_popup_key_style,
    compute_popup_mode_heading_style, compute_popup_prefix_style,
};
use super::{get_text_width, place_screen_rect, write_text_clipped, write_text_fitted, DrawnRows};

/// The popup's title: `Keybindings · v` followed by koshi's version.
pub(super) const KEYBINDING_HINT_POPUP_VERSION_TITLE_TEXT: &str =
    concat!("Keybindings · v", env!("CARGO_PKG_VERSION"));

/// Draw the popup at `popup_layout` over every cell drawn before it, in this
/// order:
///
/// 1. Draws the floating chrome ([`draw_floating_frame`]) in the focused border
///    style, and writes [`KEYBINDING_HINT_POPUP_VERSION_TITLE_TEXT`] in the title
///    cells.
/// 2. Writes the content rows from `keybinding_hint_popup.first_shown_row_index`,
///    one per body row. The text of a row starts one blank column into the body
///    and ends one blank column before its end:
///    - a mode heading in the mode heading style, then its current mode mark
///      text two cells after it in the current mode mark style, or from the
///      text's first cell on a row with no heading text;
///    - a rule row as `─` across the text width, in the heading rule style;
///    - a prefix heading's path text, `Normal ›`, in the heading path style,
///      and its heading text right after it in the prefix style;
///    - a binding's keys from the text's first cell in the key style, and its
///      label two cells after the key column, in the prefix style when a key
///      of the binding opens longer bindings and in the default style
///      otherwise.
///
///    Text wider than its cells ends in `…`.
/// 3. While the content holds more rows than the body, writes the rows shown
///    and the row count, ` 21–43 of 140 `, on the bottom border, ending two
///    cells before its right corner, when that text fits between the corners.
///
/// Every step runs only over the rows `drawn_rows` draws. A popup on no drawn
/// row is not drawn.
///
/// Example: a body 30 columns wide with a key column of 6 cells reads
/// `│ Normal  ● current          │`, `│ ──────────────────────────── │` and
/// `│ Ctrl+p  PANE                 │`.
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
    draw_floating_frame(
        popup_area,
        frame_style,
        theme.border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
    if let Some(title_rect) = popup_layout.title_rect {
        if drawn_rows.is_row_drawn(title_rect.origin.row) {
            write_text_fitted(
                screen_buffer,
                title_rect,
                KEYBINDING_HINT_POPUP_VERSION_TITLE_TEXT,
                frame_style,
            );
        }
    }

    let body_rect = popup_layout.body_rect;
    let text_column_count = popup_layout.get_text_column_count();
    let text_start_column = body_rect.origin.column + 1;
    let text_end_column = text_start_column + text_column_count;
    let label_start_column = text_start_column
        .saturating_add(popup_content.key_column_count)
        .saturating_add(KEY_LABEL_GAP_COLUMN_COUNT);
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
        let mut write_row_text = |start_column: u16, text: &str, style| {
            let shown_column_count = text_end_column.saturating_sub(start_column);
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
                current_mode_mark_text,
            } => {
                write_row_text(
                    text_start_column,
                    heading_text,
                    compute_popup_mode_heading_style(theme),
                );
                let mark_start_column = if heading_text.is_empty() {
                    text_start_column
                } else {
                    text_start_column
                        .saturating_add(get_text_width(heading_text))
                        .saturating_add(CURRENT_MODE_MARK_GAP_COLUMN_COUNT)
                };
                write_row_text(
                    mark_start_column,
                    current_mode_mark_text,
                    compute_popup_current_mode_mark_style(theme),
                );
            }
            KeybindingHintPopupRow::HeadingRule => write_row_text(
                text_start_column,
                &"─".repeat(usize::from(text_column_count)),
                compute_popup_heading_rule_style(theme),
            ),
            KeybindingHintPopupRow::PrefixHeading {
                path_text,
                heading_text,
            } => {
                write_row_text(
                    text_start_column,
                    path_text,
                    compute_popup_heading_path_style(),
                );
                write_row_text(
                    text_start_column.saturating_add(get_text_width(path_text)),
                    heading_text,
                    compute_popup_prefix_style(theme),
                );
            }
            KeybindingHintPopupRow::Binding {
                key_text,
                action_label,
                is_prefix_key,
            } => {
                write_row_text(text_start_column, key_text, compute_popup_key_style(theme));
                let label_style = if *is_prefix_key {
                    compute_popup_prefix_style(theme)
                } else {
                    Style::default()
                };
                write_row_text(label_start_column, action_label, label_style);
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
