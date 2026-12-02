//! Tests for where the file upload card and its buttons sit.

use super::*;

/// A pane area of `column_count` x `row_count` cells at `(0, 1)`.
fn build_pane_area(column_count: u16, row_count: u16) -> RatatuiRect {
    RatatuiRect::new(0, 1, column_count, row_count)
}

#[test]
fn a_progress_card_sits_centered_on_the_last_rows_of_the_pane_area() {
    let card_layout = find_file_upload_card_layout(
        FileUploadCard {
            card_kind: FileUploadCardKind::Progress,
            text_column_count: 20,
            hovered_button: None,
        },
        build_pane_area(80, 24),
    )
    .expect("the card fits");

    assert_eq!(
        card_layout,
        FileUploadCardLayout {
            card_rect: Rect::from_origin_and_size(
                Point {
                    column: 24,
                    row: 22
                },
                Size {
                    column_count: 32,
                    row_count: 3
                },
            ),
            text_rect: Rect::from_origin_and_size(
                Point {
                    column: 26,
                    row: 23
                },
                Size {
                    column_count: 20,
                    row_count: 1
                },
            ),
            button_rects: vec![(
                FileUploadCardButton::Stop,
                Rect::from_origin_and_size(
                    Point {
                        column: 48,
                        row: 23
                    },
                    Size {
                        column_count: 6,
                        row_count: 1
                    },
                ),
            )],
        }
    );
    assert_eq!(
        card_layout.find_button_at(Point {
            column: 53,
            row: 23
        }),
        Some(FileUploadCardButton::Stop)
    );
    assert_eq!(
        card_layout.find_button_at(Point {
            column: 54,
            row: 23
        }),
        None
    );
}

#[test]
fn a_question_card_wider_than_the_pane_area_cuts_its_text_and_keeps_both_buttons() {
    let card_layout = find_file_upload_card_layout(
        FileUploadCard {
            card_kind: FileUploadCardKind::Question,
            text_column_count: 200,
            hovered_button: None,
        },
        build_pane_area(60, 10),
    )
    .expect("the card fits");

    assert_eq!(card_layout.card_rect.size.column_count, 60);
    assert_eq!(
        card_layout.text_rect.size.column_count,
        60 - 4 - 2 - 8 - 2 - 16
    );
    assert_eq!(
        card_layout
            .button_rects
            .iter()
            .map(|(card_button, button_rect)| (*card_button, button_rect.origin.column))
            .collect::<Vec<_>>(),
        vec![
            (FileUploadCardButton::Upload, 2 + 28 + 2),
            (FileUploadCardButton::PasteText, 2 + 28 + 2 + 8 + 2),
        ]
    );
}

#[test]
fn a_pane_area_with_no_room_for_the_buttons_or_three_rows_draws_no_card() {
    let progress_card = FileUploadCard {
        card_kind: FileUploadCardKind::Progress,
        text_column_count: 5,
        hovered_button: None,
    };
    assert_eq!(
        find_file_upload_card_layout(progress_card, build_pane_area(12, 10)),
        None
    );
    assert!(find_file_upload_card_layout(progress_card, build_pane_area(13, 10)).is_some());
    assert_eq!(
        find_file_upload_card_layout(progress_card, build_pane_area(80, 2)),
        None
    );
}
