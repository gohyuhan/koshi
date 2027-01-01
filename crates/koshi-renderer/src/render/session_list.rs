//! The viewer's session list, drawn over the panes, the toast and the prompt
//! card, and under the keybinding hint popup.

use ratatui::buffer::Buffer;
use ratatui::style::{Modifier, Style};

use crate::floating_chrome::{SESSION_LIST_FIND_FRAME_KEYS, SESSION_LIST_FRAME_KEYS};
use crate::notification::build_row_rect;
use crate::pane_label::fit_pane_label;
use crate::session_list::{
    SessionListContent, SessionListDrawnRow, SessionListLayout, MACHINE_STATE_GAP_COLUMN_COUNT,
    NOTE_INDENT_COLUMN_COUNT, SESSION_LIST_TITLE_TEXT,
};
use crate::snapshot::KeymapHints;
use crate::theme::Theme;

use super::floating::{draw_floating_frame, draw_frame_keys, write_frame_label};
use super::style::{
    compute_focused_border_style, compute_pane_folder_style, compute_popup_current_mode_mark_style,
    compute_popup_heading_rule_style, compute_popup_mode_heading_style,
    compute_waiting_tab_mark_style,
};
use super::{get_text_width, place_screen_rect, write_text_clipped, write_text_fitted, DrawnRows};

#[cfg(test)]
mod tests;

/// The mark before the selected row.
const SELECTED_ROW_MARK_TEXT: &str = "▌";

/// The cells before the name of a session: the selection mark and a blank.
const SESSION_INDENT_COLUMN_COUNT: u16 = 2;

/// The cells before the number of a tab.
const TAB_INDENT_COLUMN_COUNT: u16 = 4;

/// What a row that waits for a person shows, and its short form.
const WAITING_TEXT: &str = "● waiting";
const SHORT_WAITING_TEXT: &str = "●";

/// Draw the list of `content` at `layout`, in this order:
///
/// 1. The floating chrome in the focused border style, with `Sessions` in the
///    title cells.
/// 2. The find row: `Find: / to type`, or `Find: ` and the filter text, with
///    `▏` after it while the typed characters go to it.
/// 3. The rows from `content.first_shown_row_index`. The selected row starts
///    with `▌` and is in reverse video.
/// 4. The keys on the bottom border, and the rows shown and the row count
///    while some are not shown.
pub(super) fn draw_session_list(
    layout: &SessionListLayout,
    content: &SessionListContent,
    keymap_hints: &KeymapHints,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let list_area = place_screen_rect(layout.list_rect);
    if !drawn_rows.is_area_drawn(list_area) {
        return;
    }
    let frame_style = compute_focused_border_style(theme);
    draw_floating_frame(
        list_area,
        frame_style,
        theme.border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
    if let Some(title_rect) = layout.title_rect {
        if drawn_rows.is_row_drawn(title_rect.origin.row) {
            write_frame_label(
                screen_buffer,
                title_rect,
                SESSION_LIST_TITLE_TEXT,
                frame_style,
            );
        }
    }

    let text_start_column = layout.body_rect.origin.column + 1;
    let text_column_count = layout.get_text_column_count();
    let find_row = layout.find_rect.origin.row;
    if drawn_rows.is_row_drawn(find_row) {
        let find_text = if content.is_finding {
            format!("Find: {}▏", content.filter_text)
        } else if content.filter_text.is_empty() {
            "Find: / to type".to_string()
        } else {
            format!("Find: {}", content.filter_text)
        };
        write_text_fitted(
            screen_buffer,
            build_row_rect(text_start_column, find_row, text_column_count),
            &find_text,
            compute_popup_heading_rule_style(theme),
        );
    }

    let body_row_count = usize::from(layout.body_rect.size.row_count);
    let shown_rows = content
        .rows
        .iter()
        .enumerate()
        .skip(content.first_shown_row_index)
        .take(body_row_count);
    for (body_row_index, (row_index, drawn_row)) in (0u16..).zip(shown_rows) {
        let screen_row = layout.body_rect.origin.row + body_row_index;
        if !drawn_rows.is_row_drawn(screen_row) {
            continue;
        }
        let row_rect = build_row_rect(text_start_column, screen_row, text_column_count);
        draw_session_list_row(drawn_row, row_rect, theme, screen_buffer);
        if content.selected_row_index == Some(row_index) {
            write_text_clipped(
                screen_buffer,
                build_row_rect(text_start_column, screen_row, 1),
                SELECTED_ROW_MARK_TEXT,
                frame_style,
            );
            screen_buffer.set_style(
                place_screen_rect(row_rect),
                Style::default().add_modifier(Modifier::REVERSED),
            );
        }
    }

    let row_count = content.rows.len();
    let position_text = (row_count > body_row_count).then(|| {
        let last_shown_row_number = (content.first_shown_row_index + body_row_count).min(row_count);
        format!(
            " {}–{last_shown_row_number} of {row_count} ",
            content.first_shown_row_index + 1
        )
    });
    let frame_keys = if content.is_finding {
        SESSION_LIST_FIND_FRAME_KEYS
    } else {
        SESSION_LIST_FRAME_KEYS
    };
    draw_frame_keys(
        list_area,
        frame_keys,
        keymap_hints,
        position_text.as_deref(),
        frame_style,
        drawn_rows,
        screen_buffer,
    );
}

/// Draw `drawn_row` in `row_rect`.
fn draw_session_list_row(
    drawn_row: &SessionListDrawnRow,
    row_rect: koshi_core::geometry::Rect,
    theme: &Theme,
    screen_buffer: &mut Buffer,
) {
    let row = row_rect.origin.row;
    let start_column = row_rect.origin.column;
    let column_count = row_rect.size.column_count;
    let mut write_at = |offset: u16, text: &str, style: Style| {
        let shown_column_count = column_count.saturating_sub(offset);
        if shown_column_count > 0 && !text.is_empty() {
            write_text_fitted(
                screen_buffer,
                build_row_rect(start_column + offset, row, shown_column_count),
                text,
                style,
            );
        }
    };
    match drawn_row {
        SessionListDrawnRow::Machine {
            machine_name,
            state_text,
        } => {
            write_at(0, machine_name, compute_popup_mode_heading_style(theme));
            let state_offset =
                get_text_width(machine_name).saturating_add(MACHINE_STATE_GAP_COLUMN_COUNT);
            write_at(state_offset, state_text, compute_pane_folder_style(theme));
        }
        SessionListDrawnRow::Note { note_text } => {
            write_at(
                NOTE_INDENT_COLUMN_COUNT,
                note_text,
                compute_pane_folder_style(theme),
            );
        }
        SessionListDrawnRow::Session {
            session_name,
            tab_count,
            is_waiting,
            is_shown,
            ..
        } => {
            let tab_count_text = match tab_count {
                1 => "1 tab".to_string(),
                _ => format!("{tab_count} tabs"),
            };
            // The right side gives up its tab count, then the word of its
            // waiting mark, before the name is cut.
            let name_column_count = get_text_width(session_name);
            let room_for_right_side =
                column_count.saturating_sub(SESSION_INDENT_COLUMN_COUNT + name_column_count + 2);
            let build_right_side = |tab_count_text: Option<&str>, waiting_text: &str| {
                [
                    tab_count_text,
                    is_shown.then_some("here"),
                    is_waiting.then_some(waiting_text),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<&str>>()
                .join("  ")
            };
            let mut right_side = build_right_side(Some(&tab_count_text), WAITING_TEXT);
            if get_text_width(&right_side) > room_for_right_side {
                right_side = build_right_side(None, WAITING_TEXT);
            }
            if get_text_width(&right_side) > room_for_right_side {
                right_side = build_right_side(None, SHORT_WAITING_TEXT);
            }
            let right_column_count = get_text_width(&right_side);
            let name_room =
                column_count.saturating_sub(SESSION_INDENT_COLUMN_COUNT + right_column_count + 1);
            let shown_name = fit_pane_label(Some(session_name), None, name_room).name_text;
            write_at(SESSION_INDENT_COLUMN_COUNT, &shown_name, Style::default());
            write_at(
                column_count.saturating_sub(right_column_count),
                &right_side,
                compute_popup_current_mode_mark_style(theme),
            );
        }
        SessionListDrawnRow::Tab {
            tab_number,
            tab_label,
            pane_folder,
            is_waiting,
            ..
        } => {
            let number_text = tab_number.to_string();
            let waiting_text = if *is_waiting { WAITING_TEXT } else { "" };
            let label_offset = TAB_INDENT_COLUMN_COUNT + get_text_width(&number_text) + 1;
            let waiting_column_count = get_text_width(waiting_text);
            let label_room = column_count.saturating_sub(label_offset + waiting_column_count + 1);
            let fitted_label = fit_pane_label(Some(tab_label), pane_folder.as_deref(), label_room);
            write_at(TAB_INDENT_COLUMN_COUNT, &number_text, Style::default());
            write_at(label_offset, &fitted_label.name_text, Style::default());
            write_at(
                label_offset + get_text_width(&fitted_label.name_text) + 2,
                &fitted_label.folder_text,
                compute_pane_folder_style(theme),
            );
            write_at(
                column_count.saturating_sub(waiting_column_count),
                waiting_text,
                compute_waiting_tab_mark_style(theme),
            );
        }
        SessionListDrawnRow::NewSession { .. } => {
            write_at(
                SESSION_INDENT_COLUMN_COUNT,
                "+ new session",
                Style::default(),
            );
        }
    }
}
