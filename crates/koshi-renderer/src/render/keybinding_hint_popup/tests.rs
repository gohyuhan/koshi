//! Tests for drawing the keybinding hint popup: its floating chrome and
//! title, the section title, key and label of each row, the rows from the
//! scrolled row, the shown rows and row count on the bottom border only while
//! the rows outgrow the body, a label cut with `…`, the row styles, the popup
//! over the too-small overlay and the display width of its keys there, the
//! closed popup, and the listed rows.

use super::*;

use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier};

use koshi_core::geometry::Size;

use crate::floating_pane_tray::tests::build_tray_test_render_snapshot;
use crate::images::ImageRenderMode;
use crate::notification::tests::build_test_notification_view;
use crate::notification::NotificationCenterEntries;
use crate::render::tests::{
    build_too_small_render_snapshot, build_viewport_area, format_rendered_cells,
};
use crate::render::{build_frame_geometry, render_frame};
use crate::snapshot::{CommittedRegions, KeymapHints, RenderSnapshot, ViewerChrome};

/// A `40x12` viewport: the popup takes `(4, 1)` `32x10`, its title row is
/// row 2, its body `(5, 4)` `30x6` and its bottom border row 10.
const FORTY_BY_TWELVE_SIZE: Size = Size {
    column_count: 40,
    row_count: 12,
};

/// The popup's columns on a `40x12` viewport.
const POPUP_COLUMNS: std::ops::Range<u16> = 4..36;

/// Eight rows: two sections of three and four rows, a blank row between them.
fn build_eight_row_content() -> KeybindingHintPopupContent {
    KeybindingHintPopupContent {
        rows: vec![
            build_section_title_row("Normal (current)"),
            build_binding_row("Ctrl+p", "PANE"),
            build_binding_row("Ctrl+q", "Quit"),
            KeybindingHintPopupRow::Blank,
            build_section_title_row("Normal · Ctrl+p PANE"),
            build_binding_row("n", "New Pane"),
            build_binding_row("x", "Close Pane"),
            build_binding_row("s", "+1"),
        ],
        key_column_count: 6,
    }
}

/// A section title row of `title_text`.
fn build_section_title_row(title_text: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::SectionTitle {
        title_text: title_text.to_owned(),
    }
}

/// A binding row of `key_text` and `action_label`.
fn build_binding_row(key_text: &str, action_label: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::Binding {
        key_text: key_text.to_owned(),
        action_label: action_label.to_owned(),
    }
}

/// The viewer chrome of a client whose popup shows from `first_shown_row_index`.
fn build_open_popup_viewer_chrome(first_shown_row_index: usize) -> ViewerChrome {
    ViewerChrome {
        keybinding_hint_popup: Some(KeybindingHintPopup {
            first_shown_row_index,
        }),
        ..ViewerChrome::default()
    }
}

/// Paint the rows `drawn_rows` of `render_snapshot` with `viewer_chrome` and
/// `popup_content` over the compiled-in region solve of its viewport into
/// `render_buffer`, in the default theme.
fn render_popup_frame_rows(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: ViewerChrome,
    popup_content: Option<&KeybindingHintPopupContent>,
    drawn_rows: DrawnRows<'_>,
    render_buffer: &mut Buffer,
) {
    render_frame(
        &build_frame_geometry(
            render_snapshot,
            &CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0),
            viewer_chrome,
            build_viewport_area(render_snapshot),
            &Theme::default(),
        ),
        &KeymapHints::default(),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        popup_content,
        drawn_rows,
        render_buffer,
    );
}

/// Paint every row of a `40x12` session with `viewer_chrome` and
/// `popup_content` into a fresh buffer.
fn render_popup_frame(
    viewer_chrome: ViewerChrome,
    popup_content: Option<&KeybindingHintPopupContent>,
) -> Buffer {
    let render_snapshot = build_tray_test_render_snapshot(FORTY_BY_TWELVE_SIZE, &[]);
    let mut render_buffer = Buffer::empty(build_viewport_area(&render_snapshot));
    render_popup_frame_rows(
        &render_snapshot,
        viewer_chrome,
        popup_content,
        DrawnRows::Every,
        &mut render_buffer,
    );
    render_buffer
}

/// The popup's row `row_index` as text.
fn format_popup_row(render_buffer: &Buffer, row_index: u16) -> String {
    format_rendered_cells(render_buffer, row_index, POPUP_COLUMNS)
}

/// A body row of a 30-column body that shows `text` from its second cell.
fn format_body_text_row(text: &str) -> String {
    format!("│ {text:<28} │")
}

/// A body row of a 30-column body that shows `key_text` in a 6-cell key
/// column and `action_label` two cells after it.
fn format_body_binding_row(key_text: &str, action_label: &str) -> String {
    format!("│ {key_text:<6}  {action_label:<20} │")
}

/// The foreground and the modifiers of the cell at `(column, row)`.
fn get_cell_color_and_modifier(render_buffer: &Buffer, column: u16, row: u16) -> (Color, Modifier) {
    let cell = &render_buffer[(column, row)];
    (cell.fg, cell.modifier)
}

#[test]
fn an_open_popup_draws_its_chrome_its_title_and_its_rows_from_the_first_row() {
    let popup_content = build_eight_row_content();

    let render_buffer = render_popup_frame(build_open_popup_viewer_chrome(0), Some(&popup_content));

    assert_eq!(
        (1..11)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format!("┌{}┐", "─".repeat(30)),
            format!("│ Keybindings{}✕  │", " ".repeat(15)),
            format!("├{}┤", "─".repeat(30)),
            format_body_text_row("Normal (current)"),
            format_body_binding_row("Ctrl+p", "PANE"),
            format_body_binding_row("Ctrl+q", "Quit"),
            format_body_text_row(""),
            format_body_text_row("Normal · Ctrl+p PANE"),
            format_body_binding_row("n", "New Pane"),
            format!("└{} 1–6 of 8 ─┘", "─".repeat(19)),
        ]
    );
}

#[test]
fn a_scrolled_popup_draws_its_rows_from_the_scrolled_row() {
    let popup_content = build_eight_row_content();

    let render_buffer = render_popup_frame(build_open_popup_viewer_chrome(2), Some(&popup_content));

    assert_eq!(
        (4..11)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_body_binding_row("Ctrl+q", "Quit"),
            format_body_text_row(""),
            format_body_text_row("Normal · Ctrl+p PANE"),
            format_body_binding_row("n", "New Pane"),
            format_body_binding_row("x", "Close Pane"),
            format_body_binding_row("s", "+1"),
            format!("└{} 3–8 of 8 ─┘", "─".repeat(19)),
        ]
    );
}

#[test]
fn rows_that_fit_the_body_draw_no_row_count_and_leave_the_rest_blank() {
    let popup_content = KeybindingHintPopupContent {
        rows: vec![
            build_section_title_row("Locked (current)"),
            build_binding_row("Ctrl+g", "Unlock"),
        ],
        key_column_count: 6,
    };

    let render_buffer = render_popup_frame(build_open_popup_viewer_chrome(0), Some(&popup_content));

    assert_eq!(
        (4..11)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_body_text_row("Locked (current)"),
            format_body_binding_row("Ctrl+g", "Unlock"),
            format_body_text_row(""),
            format_body_text_row(""),
            format_body_text_row(""),
            format_body_text_row(""),
            format!("└{}┘", "─".repeat(30)),
        ]
    );
}

#[test]
fn a_label_wider_than_its_cells_ends_in_an_ellipsis() {
    let popup_content = KeybindingHintPopupContent {
        rows: vec![build_binding_row("Alt+/", "Toggle Keybinding Hint Popup")],
        key_column_count: 6,
    };

    let render_buffer = render_popup_frame(build_open_popup_viewer_chrome(0), Some(&popup_content));

    assert_eq!(
        format_popup_row(&render_buffer, 4),
        format_body_binding_row("Alt+/", "Toggle Keybinding H…")
    );
}

#[test]
fn each_row_part_takes_its_style() {
    let popup_content = build_eight_row_content();
    let theme = Theme::default();

    let render_buffer = render_popup_frame(build_open_popup_viewer_chrome(0), Some(&popup_content));

    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 4, 1),
        (theme.focused_border_color, Modifier::BOLD),
        "the border ring"
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 6, 2),
        (theme.focused_border_color, Modifier::BOLD),
        "the title"
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 6, 4),
        (theme.accent_color, Modifier::BOLD),
        "a section title"
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 6, 5),
        (theme.hover_border_color, Modifier::BOLD),
        "a key"
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 14, 5),
        (Color::Reset, Modifier::empty()),
        "a label"
    );
}

#[test]
fn a_popup_draws_over_the_too_small_overlay() {
    let render_snapshot = build_too_small_render_snapshot(FORTY_BY_TWELVE_SIZE);
    let popup_content = build_eight_row_content();
    let mut render_buffer = Buffer::empty(build_viewport_area(&render_snapshot));

    render_popup_frame_rows(
        &render_snapshot,
        build_open_popup_viewer_chrome(0),
        Some(&popup_content),
        DrawnRows::Every,
        &mut render_buffer,
    );

    assert_eq!(
        format_popup_row(&render_buffer, 4),
        format_body_text_row("Normal (current)")
    );
    assert_eq!(
        format_popup_row(&render_buffer, 6),
        format_body_binding_row("Ctrl+q", "Quit"),
        "the popup's row covers the overlay's middle row"
    );
}

#[test]
fn a_key_drawn_over_the_too_small_overlay_takes_its_display_width() {
    let render_snapshot = build_too_small_render_snapshot(FORTY_BY_TWELVE_SIZE);
    let popup_content = KeybindingHintPopupContent {
        rows: vec![build_binding_row("\u{17D8}", "Mark")],
        key_column_count: 1,
    };
    let mut render_buffer = Buffer::empty(build_viewport_area(&render_snapshot));

    render_popup_frame_rows(
        &render_snapshot,
        build_open_popup_viewer_chrome(0),
        Some(&popup_content),
        DrawnRows::Every,
        &mut render_buffer,
    );

    assert_eq!(render_buffer[(6, 4)].symbol(), "\u{17D8}");
    assert_eq!(render_buffer[(6, 4)].cell_width(), 1);
}

#[test]
fn a_closed_popup_or_no_content_draws_no_popup() {
    let popup_content = build_eight_row_content();
    let closed_popup_buffer = render_popup_frame(ViewerChrome::default(), Some(&popup_content));
    let no_content_buffer = render_popup_frame(build_open_popup_viewer_chrome(0), None);
    let plain_buffer = render_popup_frame(ViewerChrome::default(), None);

    assert_eq!(closed_popup_buffer, plain_buffer);
    assert_eq!(no_content_buffer, plain_buffer);
}

#[test]
fn each_listed_row_draws_the_open_popup_as_a_frame_of_every_row_and_other_rows_keep_their_cells() {
    let render_snapshot = build_tray_test_render_snapshot(FORTY_BY_TWELVE_SIZE, &[]);
    let popup_content = build_eight_row_content();
    let viewer_chrome = build_open_popup_viewer_chrome(0);
    let viewport_area = build_viewport_area(&render_snapshot);
    let mut every_row_buffer = Buffer::empty(viewport_area);
    render_popup_frame_rows(
        &render_snapshot,
        viewer_chrome,
        Some(&popup_content),
        DrawnRows::Every,
        &mut every_row_buffer,
    );
    let row_width = usize::from(viewport_area.width);
    let list_row_cells = |render_buffer: &Buffer, row_index: u16| {
        let row_start = usize::from(row_index) * row_width;
        render_buffer.content[row_start..row_start + row_width].to_vec()
    };

    // The popup takes rows 1 to 10: row 2 holds its title, rows 4 to 9 its
    // body, row 10 the row count, and row 11 lies below it.
    for listed_rows in [vec![2], vec![5], vec![3, 4, 10], vec![0, 8, 11], vec![11]] {
        let mut listed_row_buffer = Buffer::empty(viewport_area);
        for stale_cell in &mut listed_row_buffer.content {
            stale_cell.set_symbol("Z");
        }
        let stale_row_cells = list_row_cells(&listed_row_buffer, 0);

        render_popup_frame_rows(
            &render_snapshot,
            viewer_chrome,
            Some(&popup_content),
            DrawnRows::Listed(&listed_rows),
            &mut listed_row_buffer,
        );

        for row_index in 0..viewport_area.height {
            let expected_row_cells = if listed_rows.contains(&row_index) {
                list_row_cells(&every_row_buffer, row_index)
            } else {
                stale_row_cells.clone()
            };
            assert_eq!(
                list_row_cells(&listed_row_buffer, row_index),
                expected_row_cells,
                "listed rows {listed_rows:?}, row {row_index}"
            );
        }
    }
}
