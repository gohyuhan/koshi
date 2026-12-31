//! Tests for where the prompt card and its buttons sit.

use super::*;

/// A pane area of `column_count` x `row_count` cells at `(0, 1)`.
fn build_pane_area(column_count: u16, row_count: u16) -> RatatuiRect {
    RatatuiRect::new(0, 1, column_count, row_count)
}

#[test]
fn a_progress_card_sits_centered_on_the_last_rows_of_the_pane_area() {
    let card_layout = find_prompt_card_layout(
        PromptCard {
            card_kind: PromptCardKind::FileUploadProgress,
            text_column_count: 20,
            hovered_button: None,
        },
        build_pane_area(80, 24),
    )
    .expect("the card fits");

    assert_eq!(
        card_layout,
        PromptCardLayout {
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
                PromptCardButton::Stop,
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
        Some(PromptCardButton::Stop)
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
fn a_question_card_in_a_three_row_pane_area_cuts_its_text_and_keeps_both_buttons() {
    let card_layout = find_prompt_card_layout(
        PromptCard {
            card_kind: PromptCardKind::FileUploadQuestion,
            text_column_count: 200,
            hovered_button: None,
        },
        build_pane_area(60, 3),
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
            (PromptCardButton::Upload, 2 + 28 + 2),
            (PromptCardButton::PasteText, 2 + 28 + 2 + 8 + 2),
        ]
    );
}

#[test]
fn a_pane_area_too_narrow_for_one_row_puts_the_buttons_under_the_text() {
    let card_layout = find_prompt_card_layout(
        PromptCard {
            card_kind: PromptCardKind::FileUploadQuestion,
            text_column_count: 200,
            hovered_button: None,
        },
        build_pane_area(40, 10),
    )
    .expect("the card fits");

    assert_eq!(
        card_layout.card_rect,
        Rect::from_origin_and_size(
            Point { column: 0, row: 7 },
            Size {
                column_count: 40,
                row_count: 4
            },
        )
    );
    assert_eq!(
        card_layout.text_rect,
        Rect::from_origin_and_size(
            Point { column: 2, row: 8 },
            Size {
                column_count: 36,
                row_count: 1
            },
        )
    );
    assert_eq!(
        card_layout
            .button_rects
            .iter()
            .map(|(card_button, button_rect)| (*card_button, button_rect.origin))
            .collect::<Vec<_>>(),
        vec![
            (PromptCardButton::Upload, Point { column: 2, row: 9 }),
            (PromptCardButton::PasteText, Point { column: 12, row: 9 }),
        ]
    );
}

#[test]
fn a_pane_area_with_no_room_for_the_buttons_or_three_rows_draws_no_card() {
    let progress_card = PromptCard {
        card_kind: PromptCardKind::FileUploadProgress,
        text_column_count: 5,
        hovered_button: None,
    };
    assert_eq!(
        find_prompt_card_layout(progress_card, build_pane_area(9, 10)),
        None
    );
    assert!(find_prompt_card_layout(progress_card, build_pane_area(10, 10)).is_some());
    assert_eq!(
        find_prompt_card_layout(progress_card, build_pane_area(12, 3)),
        None
    );
    assert!(find_prompt_card_layout(progress_card, build_pane_area(13, 3)).is_some());
    assert_eq!(
        find_prompt_card_layout(progress_card, build_pane_area(80, 2)),
        None
    );
}
