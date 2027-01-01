//! What a session row keeps as its columns run out, and how the selected row
//! is drawn.

use ratatui::layout::Rect as RatatuiRect;

use koshi_core::geometry::Size;
use koshi_core::ids::SessionId;

use super::*;
use crate::session_list::{find_session_list_layout, SessionListEntry};

/// The screen rows of a list that holds one waiting, shown session of 3 tabs
/// named `session_name`, on a viewer `column_count` wide.
fn draw_one_session(session_name: &str, column_count: u16) -> (Vec<String>, Buffer) {
    let layout = find_session_list_layout(Size {
        column_count,
        row_count: 12,
    })
    .expect("the list has room");
    let content = SessionListContent {
        rows: vec![SessionListDrawnRow::Session {
            session_list_entry: SessionListEntry::Session {
                machine_index: 0,
                session_id: SessionId::new(),
            },
            session_name: session_name.to_string(),
            tab_count: 3,
            is_waiting: true,
            is_shown: true,
        }],
        selected_row_index: Some(0),
        ..SessionListContent::default()
    };
    let mut buffer = Buffer::empty(RatatuiRect::new(0, 0, column_count, 12));
    draw_session_list(
        &layout,
        &content,
        &KeymapHints::default(),
        &Theme::default(),
        DrawnRows::Every,
        &mut buffer,
    );
    let screen_rows = (0..12)
        .map(|row| {
            (0..column_count)
                .map(|column| buffer[(column, row)].symbol())
                .collect()
        })
        .collect();
    (screen_rows, buffer)
}

#[test]
fn a_session_row_gives_up_its_tab_count_then_its_word_then_its_name() {
    let session_name = "the-storefront-rewrite";
    for (column_count, expected_row) in [
        (
            56,
            "│ ▌ the-storefront-rewrite     3 tabs  here  ● waiting │",
        ),
        (46, "│ ▌ the-storefront-rewrite   here  ● waiting │"),
        (38, "│ ▌ the-storefront-rewrite   here  ● │"),
        (28, "│ ▌ the-storefron… here  ● │"),
    ] {
        let (screen_rows, _) = draw_one_session(session_name, column_count);

        assert_eq!(screen_rows[3].trim_end(), expected_row, "{column_count}");
    }
}

#[test]
fn the_selected_row_is_reversed_and_the_others_are_not() {
    let (_, buffer) = draw_one_session("quiet-lake", 40);

    assert!(buffer[(4, 3)].modifier.contains(Modifier::REVERSED));
    assert!(!buffer[(4, 2)].modifier.contains(Modifier::REVERSED));
}
