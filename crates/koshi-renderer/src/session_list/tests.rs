//! Where the session list stands, and how its machine rows and notes wrap.

use koshi_core::geometry::Point;

use super::*;

fn build_size(column_count: u16, row_count: u16) -> Size {
    Size {
        column_count,
        row_count,
    }
}

#[test]
fn the_list_stands_in_the_middle_of_every_size() {
    for (viewport_size, origin, list_size) in [
        (build_size(40, 12), (0, 1), build_size(40, 10)),
        (build_size(80, 24), (2, 1), build_size(76, 22)),
        (build_size(200, 50), (62, 14), build_size(76, 22)),
        (build_size(24, 7), (0, 1), build_size(24, 5)),
    ] {
        let layout = find_session_list_layout(viewport_size).expect("the list has room");

        assert_eq!(
            layout.list_rect,
            Rect::from_origin_and_size(
                Point {
                    column: origin.0,
                    row: origin.1,
                },
                list_size
            ),
            "{viewport_size:?}"
        );
        assert_eq!(layout.body_rect.size.row_count, list_size.row_count - 3);
        assert_eq!(layout.get_text_column_count(), list_size.column_count - 4);
    }
}

#[test]
fn a_viewer_under_24_columns_or_7_rows_has_no_list() {
    assert_eq!(find_session_list_layout(build_size(23, 24)), None);
    assert_eq!(find_session_list_layout(build_size(80, 6)), None);
}

fn build_machine_row(machine_name: &str, state_text: &str) -> SessionListDrawnRow {
    SessionListDrawnRow::Machine {
        machine_name: machine_name.to_string(),
        state_text: state_text.to_string(),
    }
}

fn build_note_row(note_text: &str) -> SessionListDrawnRow {
    SessionListDrawnRow::Note {
        note_text: note_text.to_string(),
    }
}

#[test]
fn a_state_that_does_not_fit_beside_the_name_stands_under_it_whole() {
    assert_eq!(
        build_session_list_machine_rows("desk", "no answer", 36),
        vec![build_machine_row("desk", "no answer")]
    );
    assert_eq!(
        build_session_list_machine_rows("desk", "the read could not start", 20),
        vec![
            build_machine_row("desk", ""),
            build_note_row("the read could"),
            build_note_row("not start"),
        ]
    );
    assert_eq!(
        build_session_list_machine_rows("desk", "", 20),
        vec![build_machine_row("desk", "")]
    );
    assert_eq!(build_session_list_note_rows("", 20), Vec::new());
}
