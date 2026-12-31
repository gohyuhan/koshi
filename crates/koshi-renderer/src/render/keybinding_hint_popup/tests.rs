//! Tests for drawing the keybinding hint popup: its floating chrome and
//! title, the headings, rules and bindings of each row, the rows from the
//! scrolled row, the popup fitted to its rows and the shown rows and row count
//! on the bottom border only while the rows outgrow the body, the current mode
//! mark on a row of its own, a label cut with `…`, the theme colors of each
//! row part, the popup over the too-small overlay and the display width of its
//! keys there, the closed popup, and the listed rows.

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

/// A `40x12` viewport. Content of 28 columns and at least 6 rows gives the
/// popup `(4, 1)` `32x10`: its title row is row 2, its body `(5, 4)` `30x6`
/// with text in columns 6 to 33, and its bottom border row 10.
const FORTY_BY_TWELVE_SIZE: Size = Size {
    column_count: 40,
    row_count: 12,
};

/// The popup's columns on a `40x12` viewport.
const POPUP_COLUMNS: std::ops::Range<u16> = 4..36;

/// The columns of the content of these tests: the text width of a `32`-column
/// popup.
const TEST_CONTENT_COLUMN_COUNT: u16 = 28;

/// Twelve rows with a 6-cell key column: the current mode's heading, its rule
/// and two bindings, a blank row, a prefix section of two bindings, a blank
/// row, and another mode's heading, its rule and one binding.
fn build_twelve_row_content() -> KeybindingHintPopupContent {
    build_test_content(vec![
        build_mode_heading_row("Normal", "● current"),
        KeybindingHintPopupRow::HeadingRule,
        build_binding_row("Ctrl+p", "PANE", true),
        build_binding_row("Ctrl+q", "Quit", false),
        KeybindingHintPopupRow::Blank,
        KeybindingHintPopupRow::PrefixHeading {
            path_text: "Normal ›".to_owned(),
            heading_text: " Ctrl+p PANE".to_owned(),
        },
        build_binding_row("n", "New Pane", false),
        build_binding_row("s", "+1", true),
        KeybindingHintPopupRow::Blank,
        build_mode_heading_row("Locked", ""),
        KeybindingHintPopupRow::HeadingRule,
        build_binding_row("Ctrl+g", "Unlock", false),
    ])
}

/// Content of `rows` with a 6-cell key column, 28 columns wide.
fn build_test_content(rows: Vec<KeybindingHintPopupRow>) -> KeybindingHintPopupContent {
    KeybindingHintPopupContent {
        rows,
        prefix_section_starts: Vec::new(),
        key_column_count: 6,
        content_column_count: TEST_CONTENT_COLUMN_COUNT,
    }
}

/// A mode heading row of `heading_text`, followed by `current_mode_mark_text`.
fn build_mode_heading_row(
    heading_text: &str,
    current_mode_mark_text: &str,
) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::ModeHeading {
        heading_text: heading_text.to_owned(),
        current_mode_mark_text: current_mode_mark_text.to_owned(),
    }
}

/// A binding row of `key_text` and `action_label`, whose key opens longer
/// bindings when `is_prefix_key`.
fn build_binding_row(
    key_text: &str,
    action_label: &str,
    is_prefix_key: bool,
) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::Binding {
        key_text: key_text.to_owned(),
        action_label: action_label.to_owned(),
        is_prefix_key,
    }
}

/// The viewer chrome of a client whose popup of `popup_content` shows from
/// `first_shown_row_index`.
fn build_open_popup_viewer_chrome(
    popup_content: &KeybindingHintPopupContent,
    first_shown_row_index: usize,
) -> ViewerChrome {
    ViewerChrome {
        keybinding_hint_popup: Some(KeybindingHintPopup {
            first_shown_row_index,
            content_size: popup_content.get_content_size(),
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
            &viewer_chrome,
            build_viewport_area(render_snapshot),
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        popup_content,
        None,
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

/// The top border of a 32-column popup: its title and its close button.
fn format_top_border() -> String {
    let title_text = concat!("Keybindings · v", env!("CARGO_PKG_VERSION"));
    let dash_text = "─".repeat(25 - title_text.chars().count());
    format!("╭ {title_text} {dash_text} ✕ ╮")
}

/// A body row of a 30-column body that shows `text` from its second cell.
fn format_body_text_row(text: &str) -> String {
    format!("│ {text:<28} │")
}

/// The foreground, the background and the modifiers of the cell at
/// `(column, row)`.
fn get_cell_style(render_buffer: &Buffer, column: u16, row: u16) -> (Color, Color, Modifier) {
    let cell = &render_buffer[(column, row)];
    (cell.fg, cell.bg, cell.modifier)
}

#[test]
fn an_open_popup_draws_its_chrome_its_title_and_its_rows_from_the_first_row() {
    let popup_content = build_twelve_row_content();

    let render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
    );

    assert_eq!(
        (1..11)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_top_border(),
            format_body_text_row("Normal  ● current"),
            format_body_text_row(&"─".repeat(28)),
            format_body_text_row("Ctrl+p  PANE"),
            format_body_text_row("Ctrl+q  Quit"),
            format_body_text_row(""),
            format_body_text_row("Normal › Ctrl+p PANE"),
            format_body_text_row("n       New Pane"),
            format_body_text_row("s       +1"),
            format!("╰{} 1–8 of 12 ─╯", "─".repeat(18)),
        ]
    );
}

#[test]
fn a_scrolled_popup_draws_its_rows_from_the_scrolled_row() {
    let popup_content = build_twelve_row_content();

    let render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 6),
        Some(&popup_content),
    );

    assert_eq!(
        (2..11)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_body_text_row("n       New Pane"),
            format_body_text_row("s       +1"),
            format_body_text_row(""),
            format_body_text_row("Locked"),
            format_body_text_row(&"─".repeat(28)),
            format_body_text_row("Ctrl+g  Unlock"),
            format_body_text_row(""),
            format_body_text_row(""),
            format!("╰{} 7–12 of 12 ─╯", "─".repeat(17)),
        ]
    );
}

#[test]
fn a_popup_takes_the_rows_of_its_content_and_draws_no_row_count_when_they_fit() {
    let popup_content = build_test_content(vec![
        build_mode_heading_row("Locked", "● current"),
        KeybindingHintPopupRow::HeadingRule,
        build_binding_row("Ctrl+g", "Unlock", false),
    ]);

    let render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
    );

    // Three rows give a popup of 5 rows, centered on rows 3 to 7.
    assert_eq!(
        (3..8)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_top_border(),
            format_body_text_row("Locked  ● current"),
            format_body_text_row(&"─".repeat(28)),
            format_body_text_row("Ctrl+g  Unlock"),
            format!("╰{}╯", "─".repeat(30)),
        ]
    );
}

#[test]
fn a_current_mode_mark_on_a_row_of_its_own_starts_at_the_text_start() {
    let popup_content = build_test_content(vec![
        build_mode_heading_row("Normal", ""),
        build_mode_heading_row("", "● current"),
    ]);

    let render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
    );

    // Two rows give a popup of 4 rows on rows 4 to 7, its body on rows 5
    // and 6.
    assert_eq!(
        (5..7)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_body_text_row("Normal"),
            format_body_text_row("● current"),
        ]
    );
}

#[test]
fn a_label_wider_than_its_cells_ends_in_an_ellipsis() {
    let popup_content = KeybindingHintPopupContent {
        key_column_count: 5,
        ..build_test_content(vec![build_binding_row(
            "Alt+/",
            "Toggle Keybinding Hint Popup",
            false,
        )])
    };

    let render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
    );

    // One row gives a popup of 3 rows on rows 4 to 6, its body on row 5.
    assert_eq!(
        format_popup_row(&render_buffer, 5),
        format_body_text_row("Alt+/  Toggle Keybinding Hi…")
    );
}

#[test]
fn each_row_part_takes_its_theme_color() {
    let popup_content = build_twelve_row_content();
    let theme = Theme::default();
    let ramp_start_color = theme.get_ramp_start_color();
    let ramp_end_color = theme.get_ramp_end_color();
    let default_style = (Color::Reset, Color::Reset, Modifier::empty());

    let render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
    );
    let scrolled_render_buffer = render_popup_frame(
        build_open_popup_viewer_chrome(&popup_content, 6),
        Some(&popup_content),
    );

    assert_eq!(
        get_cell_style(&render_buffer, 4, 1),
        (theme.focused_border_color, Color::Reset, Modifier::BOLD),
        "the border ring"
    );
    assert_eq!(
        get_cell_style(&render_buffer, 6, 1),
        (theme.focused_border_color, Color::Reset, Modifier::BOLD),
        "the title"
    );
    for column in [6, 11] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 2),
            (ramp_start_color, Color::Reset, Modifier::BOLD),
            "the current mode's heading, column {column}"
        );
    }
    for column in [12, 13, 23] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 2),
            default_style,
            "a blank cell around the current mode mark, column {column}"
        );
    }
    for column in [14, 22] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 2),
            (theme.accent_color, Color::Reset, Modifier::empty()),
            "the current mode mark, column {column}"
        );
    }
    for column in [6, 33] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 3),
            (
                theme.unfocused_border_color,
                Color::Reset,
                Modifier::empty()
            ),
            "the heading rule, column {column}"
        );
    }
    for column in [5, 34] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 3),
            default_style,
            "a blank padding cell beside the heading rule, column {column}"
        );
    }
    for column in [6, 11] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 4),
            (ramp_end_color, Color::Reset, Modifier::BOLD),
            "a binding's keys, column {column}"
        );
    }
    assert_eq!(
        get_cell_style(&render_buffer, 12, 4),
        default_style,
        "the gap between a binding's keys and its label"
    );
    assert_eq!(
        get_cell_style(&render_buffer, 14, 4),
        (theme.accent_color, Color::Reset, Modifier::BOLD),
        "the label of a key that opens longer bindings"
    );
    assert_eq!(
        get_cell_style(&render_buffer, 14, 5),
        default_style,
        "the label of a key that fires an action"
    );
    for column in [6, 13] {
        assert_eq!(
            get_cell_style(&render_buffer, column, 7),
            (Color::Reset, Color::Reset, Modifier::DIM),
            "a prefix heading's mode name, column {column}"
        );
    }
    assert_eq!(
        get_cell_style(&render_buffer, 15, 7),
        (theme.accent_color, Color::Reset, Modifier::BOLD),
        "a prefix heading's keys and label"
    );
    assert_eq!(
        get_cell_style(&scrolled_render_buffer, 6, 5),
        (ramp_start_color, Color::Reset, Modifier::BOLD),
        "another mode's heading"
    );
    assert_eq!(
        get_cell_style(&scrolled_render_buffer, 14, 5),
        default_style,
        "no current mode mark after another mode's heading"
    );
}

#[test]
fn a_popup_draws_over_the_too_small_overlay() {
    let render_snapshot = build_too_small_render_snapshot(FORTY_BY_TWELVE_SIZE);
    let popup_content = build_twelve_row_content();
    let mut render_buffer = Buffer::empty(build_viewport_area(&render_snapshot));

    render_popup_frame_rows(
        &render_snapshot,
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
        DrawnRows::Every,
        &mut render_buffer,
    );

    assert_eq!(
        (2..10)
            .map(|row_index| format_popup_row(&render_buffer, row_index))
            .collect::<Vec<String>>(),
        vec![
            format_body_text_row("Normal  ● current"),
            format_body_text_row(&"─".repeat(28)),
            format_body_text_row("Ctrl+p  PANE"),
            format_body_text_row("Ctrl+q  Quit"),
            format_body_text_row(""),
            format_body_text_row("Normal › Ctrl+p PANE"),
            format_body_text_row("n       New Pane"),
            format_body_text_row("s       +1"),
        ],
        "the popup's rows cover the overlay's message"
    );
}

#[test]
fn a_key_drawn_over_the_too_small_overlay_takes_its_display_width() {
    let render_snapshot = build_too_small_render_snapshot(FORTY_BY_TWELVE_SIZE);
    let popup_content = KeybindingHintPopupContent {
        key_column_count: 1,
        ..build_test_content(vec![build_binding_row("\u{17D8}", "Mark", false)])
    };
    let mut render_buffer = Buffer::empty(build_viewport_area(&render_snapshot));

    render_popup_frame_rows(
        &render_snapshot,
        build_open_popup_viewer_chrome(&popup_content, 0),
        Some(&popup_content),
        DrawnRows::Every,
        &mut render_buffer,
    );

    // One row gives a popup of 3 rows on rows 4 to 6, its body on row 5.
    assert_eq!(render_buffer[(6, 5)].symbol(), "\u{17D8}");
    assert_eq!(render_buffer[(6, 5)].cell_width(), 1);
}

#[test]
fn a_closed_popup_or_no_content_draws_no_popup() {
    let popup_content = build_twelve_row_content();
    let closed_popup_buffer = render_popup_frame(ViewerChrome::default(), Some(&popup_content));
    let no_content_buffer =
        render_popup_frame(build_open_popup_viewer_chrome(&popup_content, 0), None);
    let plain_buffer = render_popup_frame(ViewerChrome::default(), None);

    // An open popup with no content draws no popup, and the statusline's
    // button `[?]` on columns 37 to 39 of row 11 turns to reverse video.
    let mut open_button_buffer = plain_buffer.clone();
    for button_column in 37..40 {
        open_button_buffer[(button_column, 11)]
            .modifier
            .insert(Modifier::REVERSED);
    }
    assert_eq!(closed_popup_buffer, plain_buffer);
    assert_eq!(no_content_buffer, open_button_buffer);
}

#[test]
fn each_listed_row_draws_the_open_popup_as_a_frame_of_every_row_and_other_rows_keep_their_cells() {
    let render_snapshot = build_tray_test_render_snapshot(FORTY_BY_TWELVE_SIZE, &[]);
    let popup_content = build_twelve_row_content();
    let viewer_chrome = build_open_popup_viewer_chrome(&popup_content, 0);
    let viewport_area = build_viewport_area(&render_snapshot);
    let mut every_row_buffer = Buffer::empty(viewport_area);
    render_popup_frame_rows(
        &render_snapshot,
        viewer_chrome.clone(),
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
            viewer_chrome.clone(),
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
