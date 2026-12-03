//! Unit tests for the cell grid.

use super::*;

impl Cell {
    /// The allocated capacity of this cell's image-fragment list, or `0` when it
    /// holds fewer than two fragments.
    pub(crate) fn get_image_fragment_capacity(&self) -> usize {
        self.combining.as_ref().map_or(0, |extra| {
            if let ImageFragments::Many(fragments) = &extra.image_fragments {
                fragments.capacity()
            } else {
                0
            }
        })
    }
}
use crate::style::{Color, Style};

/// A blank grid in the default style — the common fixture for these tests.
fn build_default_grid(row_count: u16, column_count: u16) -> Grid {
    Grid::build_blank(row_count, column_count, Style::default())
}

/// A cell carrying a native image fragment of image source `image_source_id`
/// at source cell `(1, 2)`.
pub(crate) fn build_fragment_cell(image_source_id: u64) -> Cell {
    let mut fragment_cell = Cell::build_blank();
    fragment_cell.set_image_fragment(
        ImageCellFragment {
            image_source_id,
            source_row_index: 1,
            source_column_index: 2,
        },
        false,
    );
    fragment_cell
}

/// One default-styled, width-1 cell per character of `line_text`: `"ab"`
/// gives the cells `a` and `b`.
pub(crate) fn build_line_cells(line_text: &str) -> Vec<Cell> {
    line_text
        .chars()
        .map(|line_character| Cell::from_character(line_character, 1, Style::default()))
        .collect()
}

/// The cells of `line_text` padded with default blanks to `column_count`
/// cells: `("ab", 4)` gives `a`, `b` and two blanks.
pub(crate) fn build_padded_line_cells(line_text: &str, column_count: usize) -> Vec<Cell> {
    let mut line_cells = build_line_cells(line_text);
    line_cells.resize(column_count, Cell::build_blank());
    line_cells
}

/// The grid of `row_cells`, each row padded with `fill_style` blanks or cut
/// to `column_count` cells, every row with default metadata.
pub(crate) fn build_grid_from_rows(
    row_cells: Vec<Vec<Cell>>,
    column_count: u16,
    fill_style: Style,
) -> Grid {
    let rows_with_metadata = row_cells
        .into_iter()
        .map(|row_cells| (row_cells, RowMetadata::default()))
        .collect();
    Grid::from_rows_with_metadata(rows_with_metadata, column_count, fill_style)
}

#[test]
#[cfg(target_pointer_width = "64")]
fn a_cell_is_thirty_two_bytes() {
    // One cell per grid slot and per scrollback column: at a 10 000-line cap
    // and 200 columns, one extra byte per cell is 2 MB more per pane.
    assert_eq!(std::mem::size_of::<Cell>(), 32);
}

#[test]
fn a_cell_without_continuations_equals_one_that_had_none_added() {
    // `None` is the only representation of "no continuations"; the derived
    // equality compares it exactly.
    let mut cell = Cell::from_character('e', 1, Style::default());
    cell.push_combining('\u{301}');
    assert_eq!(cell.list_combining_characters(), &['\u{301}']);
    assert_ne!(cell, Cell::from_character('e', 1, Style::default()));
}

#[test]
fn continuations_accumulate_in_arrival_order() {
    let mut cell = Cell::from_character('a', 1, Style::default());
    assert_eq!(cell.list_combining_characters(), &[] as &[char]);
    cell.push_combining('\u{301}');
    cell.push_combining('\u{308}');
    assert_eq!(cell.list_combining_characters(), &['\u{301}', '\u{308}']);
    // The cloned cell owns its own copy of the combining characters.
    let mut cloned_cell = cell.clone();
    cloned_cell.push_combining('\u{327}');
    assert_eq!(cell.list_combining_characters(), &['\u{301}', '\u{308}']);
    assert_eq!(
        cloned_cell.list_combining_characters(),
        &['\u{301}', '\u{308}', '\u{327}']
    );
}

/// A default style with `color` as its background: the background style that
/// background-color erase (BCE) writes into erased cells.
fn build_background_style(color: Color) -> Style {
    let mut style = Style::default();
    style.set_background_color(color);
    style
}

/// Write `row_text` left-to-right into `row_index`, one default-styled character per cell.
fn write_row(grid: &mut Grid, row_index: u16, row_text: &str) {
    for (column_index, character) in row_text.chars().enumerate() {
        *grid
            .get_cell_mut(row_index, column_index as u16)
            .expect("in bounds") = Cell::from_character(character, 1, Style::default());
    }
}

/// Read `row_index` of the grid as a string; blank cells read as spaces.
fn get_row_text(grid: &Grid, row_index: u16) -> String {
    let (_, column_count) = grid.get_grid_dimensions();
    (0..column_count)
        .map(|column_index| {
            grid.get_cell(row_index, column_index)
                .map(Cell::get_character)
                .unwrap_or(' ')
        })
        .collect()
}

#[test]
fn blank_cell_is_a_space_of_width_one_in_the_default_style() {
    let cell = Cell::build_blank();
    assert_eq!(cell.character, ' ');
    assert_eq!(cell.display_width, 1);
    assert_eq!(cell.style, Style::default());
}

#[test]
fn blank_with_is_a_space_of_width_one_in_the_given_style() {
    let fill_style = build_background_style(Color::Indexed(4));
    let cell = Cell::build_blank_with_style(fill_style);
    assert_eq!(cell.character, ' ');
    assert_eq!(cell.display_width, 1);
    assert_eq!(cell.style, fill_style);
}

#[test]
fn blank_grid_has_exactly_row_and_column_counts() {
    let grid = build_default_grid(3, 5);
    assert_eq!(grid.list_row_cells().len(), 3);
    assert!(grid.list_row_cells().all(|row_cells| row_cells.len() == 5));
}

#[test]
fn blank_grid_fills_every_cell_with_a_blank() {
    let grid = build_default_grid(2, 2);
    assert!(grid
        .list_row_cells()
        .all(|row_cells| row_cells.iter().all(|cell| *cell == Cell::build_blank())));
}

#[test]
fn blank_grid_fills_every_cell_with_the_given_fill_style() {
    let fill_style = build_background_style(Color::Indexed(2));
    let grid = Grid::build_blank(2, 3, fill_style);
    assert!(grid
        .list_row_cells()
        .all(|row_cells| row_cells.iter().all(|cell| cell.get_style() == fill_style)));
}

#[test]
fn zero_rows_yields_an_empty_grid() {
    assert_eq!(build_default_grid(0, 5).list_row_cells().len(), 0);
}

#[test]
fn zero_columns_yields_rows_with_no_cells() {
    let grid = build_default_grid(2, 0);
    assert_eq!(grid.list_row_cells().len(), 2);
    assert!(grid.list_row_cells().all(<[Cell]>::is_empty));
}

#[test]
fn new_cell_round_trips_through_its_accessors() {
    let cell = Cell::from_character('A', 2, Style::default());
    assert_eq!(cell.get_character(), 'A');
    assert_eq!(cell.get_display_width(), 2);
    assert_eq!(cell.get_style(), Style::default());
}

#[test]
fn push_combining_appends_marks_without_changing_character_or_display_width() {
    let mut cell = Cell::from_character('e', 1, Style::default());
    assert_eq!(cell.list_combining_characters(), &[]);
    cell.push_combining('\u{0301}'); // combining acute
    cell.push_combining('\u{0302}'); // combining circumflex
    assert_eq!(cell.get_character(), 'e');
    assert_eq!(cell.get_display_width(), 1);
    assert_eq!(cell.list_combining_characters(), &['\u{0301}', '\u{0302}']);
}

#[test]
fn dimensions_reports_rows_then_cols() {
    assert_eq!(build_default_grid(3, 5).get_grid_dimensions(), (3, 5));
}

#[test]
fn dimensions_of_grids_with_a_zero_axis() {
    assert_eq!(build_default_grid(0, 5).get_grid_dimensions(), (0, 0));
    assert_eq!(build_default_grid(3, 0).get_grid_dimensions(), (3, 0));
}

#[test]
fn cell_returns_the_cell_for_in_range_coordinates() {
    let grid = build_default_grid(3, 5);
    assert_eq!(grid.get_cell(0, 0), Some(&Cell::build_blank()));
    assert_eq!(grid.get_cell(2, 4), Some(&Cell::build_blank()));
}

#[test]
fn cell_at_a_coordinate_equal_to_the_length_is_none() {
    let grid = build_default_grid(3, 5);
    assert_eq!(grid.get_cell(3, 0), None); // row index equals row count
    assert_eq!(grid.get_cell(0, 5), None); // column index equals column count
}

#[test]
fn cell_far_out_of_bounds_is_none() {
    assert_eq!(build_default_grid(3, 5).get_cell(100, 100), None);
}

#[test]
fn cell_mut_writes_a_cell_that_reads_back() {
    let mut grid = build_default_grid(2, 2);
    *grid.get_cell_mut(1, 1).expect("in bounds") = Cell::from_character('Z', 1, Style::default());
    assert_eq!(grid.get_cell(1, 1).map(Cell::get_character), Some('Z'));
    assert_eq!(grid.get_cell(0, 0), Some(&Cell::build_blank())); // neighbor untouched
}

#[test]
fn cell_mut_out_of_bounds_is_none() {
    let mut grid = build_default_grid(3, 5);
    assert_eq!(grid.get_cell_mut(3, 0), None);
    assert_eq!(grid.get_cell_mut(0, 5), None);
}

#[test]
fn cell_at_the_largest_coordinates_is_none() {
    let mut grid = build_default_grid(3, 5);
    assert_eq!(grid.get_cell(u16::MAX, u16::MAX), None);
    assert_eq!(grid.get_cell_mut(u16::MAX, 0), None);
    assert_eq!(grid.get_cell_mut(0, u16::MAX), None);
}

#[test]
fn list_row_cells_returns_every_row() {
    let grid = build_default_grid(3, 5);
    assert_eq!(grid.list_row_cells().len(), 3);
    assert!(grid.list_row_cells().all(|row_cells| row_cells.len() == 5));
}

#[test]
fn delete_lines_full_grid_scrolls_up_dropping_the_top_row() {
    let mut grid = build_default_grid(3, 2);
    *grid.get_cell_mut(0, 0).expect("in bounds") = Cell::from_character('a', 1, Style::default());
    *grid.get_cell_mut(1, 0).expect("in bounds") = Cell::from_character('b', 1, Style::default());
    *grid.get_cell_mut(2, 0).expect("in bounds") = Cell::from_character('c', 1, Style::default());

    // A whole-grid band scrolled up by one.
    grid.delete_lines(0, 2, 1, Style::default());

    assert_eq!(grid.get_cell(0, 0).map(Cell::get_character), Some('b')); // old row 1 rises
    assert_eq!(grid.get_cell(1, 0).map(Cell::get_character), Some('c')); // old row 2 rises
    assert_eq!(grid.get_cell(2, 0), Some(&Cell::build_blank())); // fresh blank bottom
}

#[test]
fn delete_lines_fills_the_new_bottom_row_with_the_given_fill_style() {
    let fill_style = build_background_style(Color::Indexed(4));
    let mut grid = build_default_grid(2, 3);
    grid.delete_lines(0, 1, 1, fill_style);
    // The freshly exposed bottom row carries the fill background.
    assert!((0..3).all(|column_index| {
        grid.get_cell(1, column_index).map(Cell::get_style) == Some(fill_style)
    }));
}

#[test]
fn delete_lines_preserves_dimensions() {
    let mut grid = build_default_grid(2, 4);
    grid.delete_lines(0, 1, 1, Style::default());
    assert_eq!(grid.get_grid_dimensions(), (2, 4));
}

#[test]
fn delete_lines_on_an_empty_grid_is_a_no_op() {
    let mut grid = build_default_grid(0, 5);
    grid.delete_lines(0, 0, 1, Style::default());
    assert_eq!(grid.get_grid_dimensions(), (0, 0));
    assert_eq!(grid.list_row_cells().len(), 0);
}

#[test]
fn clear_line_blanks_the_half_open_span() {
    let mut grid = build_default_grid(1, 5);
    for column_index in 0..5 {
        *grid.get_cell_mut(0, column_index).expect("in bounds") =
            Cell::from_character('x', 1, Style::default());
    }
    grid.clear_line(0, 1, 4, Style::default()); // columns 1, 2, 3; column 4 is excluded
    assert_eq!(grid.get_cell(0, 0).map(Cell::get_character), Some('x')); // before the span
    assert_eq!(grid.get_cell(0, 1), Some(&Cell::build_blank()));
    assert_eq!(grid.get_cell(0, 2), Some(&Cell::build_blank()));
    assert_eq!(grid.get_cell(0, 3), Some(&Cell::build_blank()));
    assert_eq!(grid.get_cell(0, 4).map(Cell::get_character), Some('x')); // excluded end kept
}

#[test]
fn clear_line_fills_the_span_with_the_given_fill_style() {
    let fill_style = build_background_style(Color::Indexed(1));
    let mut grid = build_default_grid(1, 5);
    for column_index in 0..5 {
        *grid.get_cell_mut(0, column_index).expect("in bounds") =
            Cell::from_character('x', 1, Style::default());
    }
    grid.clear_line(0, 1, 4, fill_style);
    assert_eq!(grid.get_cell(0, 0).map(Cell::get_character), Some('x')); // outside the span: untouched
    assert!((1..4).all(|column_index| {
        grid.get_cell(0, column_index).map(Cell::get_style) == Some(fill_style)
    }));
    assert_eq!(grid.get_cell(0, 4).map(Cell::get_character), Some('x'));
}

#[test]
fn clear_line_with_an_inverted_range_is_a_no_op() {
    let mut grid = build_default_grid(1, 3);
    *grid.get_cell_mut(0, 1).expect("in bounds") = Cell::from_character('y', 1, Style::default());
    grid.clear_line(0, 3, 1, Style::default()); // first column is after the last column
    assert_eq!(grid.get_cell(0, 1).map(Cell::get_character), Some('y'));
}

#[test]
fn clear_line_clamps_an_oversized_span() {
    let mut grid = build_default_grid(1, 3);
    for column_index in 0..3 {
        *grid.get_cell_mut(0, column_index).expect("in bounds") =
            Cell::from_character('z', 1, Style::default());
    }
    grid.clear_line(0, 0, 99, Style::default()); // runs past the row width without panicking
    assert!(
        (0..3).all(|column_index| { grid.get_cell(0, column_index) == Some(&Cell::build_blank()) })
    );
}

#[test]
fn clear_line_on_an_out_of_range_row_is_a_no_op() {
    let mut grid = build_default_grid(2, 2);
    *grid.get_cell_mut(0, 0).expect("in bounds") = Cell::from_character('q', 1, Style::default());
    grid.clear_line(9, 0, 2, Style::default()); // row is out of range
    assert_eq!(grid.get_cell(0, 0).map(Cell::get_character), Some('q'));
}

#[test]
fn insert_cells_shifts_right_and_drops_overflow() {
    let mut grid = build_default_grid(1, 5);
    write_row(&mut grid, 0, "abcde");
    grid.insert_cells_in_columns(0, 2, 4, 2, Style::default()); // two blanks at column_index 2
    assert_eq!(get_row_text(&grid, 0), "ab  c"); // c shifts right; d, e fall off
}

#[test]
fn insert_cells_with_excess_count_blanks_to_the_edge() {
    let mut grid = build_default_grid(1, 4);
    write_row(&mut grid, 0, "abcd");
    grid.insert_cells_in_columns(0, 1, 3, 99, Style::default()); // far more than fits
    assert_eq!(get_row_text(&grid, 0), "a   "); // everything from column 1 is pushed off
    assert_eq!(grid.get_grid_dimensions(), (1, 4)); // column count is preserved
}

#[test]
fn insert_cells_fills_with_the_given_style() {
    let fill_style = build_background_style(Color::Indexed(3));
    let mut grid = build_default_grid(1, 3);
    write_row(&mut grid, 0, "abc");
    grid.insert_cells_in_columns(0, 0, 2, 1, fill_style);
    assert_eq!(grid.get_cell(0, 0).map(Cell::get_style), Some(fill_style)); // inserted blank carries fill_style
}

#[test]
fn insert_cells_out_of_bounds_is_a_no_op() {
    let mut grid = build_default_grid(2, 3);
    write_row(&mut grid, 0, "xyz");
    grid.insert_cells_in_columns(9, 0, 2, 1, Style::default()); // row is out of range
    grid.insert_cells_in_columns(0, 9, 2, 1, Style::default()); // column is out of range
    assert_eq!(get_row_text(&grid, 0), "xyz");
}

#[test]
fn delete_cells_pulls_left_and_pads_the_right() {
    let mut grid = build_default_grid(1, 5);
    write_row(&mut grid, 0, "abcde");
    grid.delete_cells_in_columns(0, 1, 4, 2, Style::default()); // remove b, c
    assert_eq!(get_row_text(&grid, 0), "ade  ");
}

#[test]
fn delete_cells_clamps_delete_count_and_preserves_column_count() {
    let mut grid = build_default_grid(1, 4);
    write_row(&mut grid, 0, "abcd");
    grid.delete_cells_in_columns(0, 2, 3, 99, Style::default()); // delete count exceeds the cells to the right
    assert_eq!(get_row_text(&grid, 0), "ab  ");
    assert_eq!(grid.get_grid_dimensions(), (1, 4)); // column count must not grow
}

#[test]
fn delete_cells_fills_with_the_given_style() {
    let fill_style = build_background_style(Color::Indexed(3));
    let mut grid = build_default_grid(1, 3);
    write_row(&mut grid, 0, "abc");
    grid.delete_cells_in_columns(0, 0, 2, 1, fill_style);
    assert_eq!(grid.get_cell(0, 2).map(Cell::get_style), Some(fill_style)); // pad cell carries fill_style
}

#[test]
fn delete_lines_scrolls_a_band_up_leaving_outside_rows() {
    let mut grid = build_default_grid(4, 3);
    write_row(&mut grid, 0, "AAA");
    write_row(&mut grid, 1, "BBB");
    write_row(&mut grid, 2, "CCC");
    write_row(&mut grid, 3, "DDD");
    grid.delete_lines(1, 2, 1, Style::default()); // band rows 1..=2
    assert_eq!(get_row_text(&grid, 0), "AAA"); // above band, kept
    assert_eq!(get_row_text(&grid, 1), "CCC"); // rose
    assert_eq!(get_row_text(&grid, 2), "   "); // blank at band bottom
    assert_eq!(get_row_text(&grid, 3), "DDD"); // below band, kept
}

#[test]
fn insert_lines_scrolls_a_band_down_dropping_the_bottom() {
    let mut grid = build_default_grid(4, 3);
    write_row(&mut grid, 0, "AAA");
    write_row(&mut grid, 1, "BBB");
    write_row(&mut grid, 2, "CCC");
    write_row(&mut grid, 3, "DDD");
    grid.insert_lines(1, 2, 1, Style::default());
    assert_eq!(get_row_text(&grid, 0), "AAA"); // above band, kept
    assert_eq!(get_row_text(&grid, 1), "   "); // blank opened
    assert_eq!(get_row_text(&grid, 2), "BBB"); // pushed down (CCC fell off band bottom)
    assert_eq!(get_row_text(&grid, 3), "DDD"); // below band, kept
}

#[test]
fn line_operations_clamp_delete_count_to_band_height() {
    let mut grid = build_default_grid(3, 2);
    write_row(&mut grid, 0, "AA");
    write_row(&mut grid, 1, "BB");
    write_row(&mut grid, 2, "CC");
    grid.delete_lines(0, 1, 99, Style::default()); // delete count exceeds the two-row band
    assert_eq!(get_row_text(&grid, 0), "  "); // whole band blanked
    assert_eq!(get_row_text(&grid, 1), "  ");
    assert_eq!(get_row_text(&grid, 2), "CC"); // outside band, kept
    assert_eq!(grid.get_grid_dimensions(), (3, 2));
}

#[test]
fn line_operations_with_an_inverted_or_out_of_bounds_band_are_no_ops() {
    let mut grid = build_default_grid(3, 2);
    write_row(&mut grid, 0, "AA");
    write_row(&mut grid, 1, "BB");
    write_row(&mut grid, 2, "CC");
    grid.delete_lines(2, 1, 1, Style::default()); // first row is after the last row
    grid.insert_lines(0, 9, 1, Style::default()); // last row is out of range
    assert_eq!(get_row_text(&grid, 0), "AA");
    assert_eq!(get_row_text(&grid, 1), "BB");
    assert_eq!(get_row_text(&grid, 2), "CC");
}

#[test]
fn delete_lines_with_a_single_row_band_blanks_only_that_row() {
    // A band with equal first and last rows, such as a collapsed scroll region,
    // one row: exactly that row is blanked.
    let mut grid = build_default_grid(3, 3);
    write_row(&mut grid, 0, "AAA");
    write_row(&mut grid, 1, "BBB");
    write_row(&mut grid, 2, "CCC");
    grid.delete_lines(1, 1, 1, Style::default());
    assert_eq!(get_row_text(&grid, 0), "AAA"); // above the band, untouched
    assert_eq!(get_row_text(&grid, 1), "   "); // the band's one row is blanked
    assert_eq!(get_row_text(&grid, 2), "CCC"); // below the band, untouched
}

#[test]
fn insert_lines_with_a_single_row_band_blanks_only_that_row() {
    let mut grid = build_default_grid(3, 3);
    write_row(&mut grid, 0, "AAA");
    write_row(&mut grid, 1, "BBB");
    write_row(&mut grid, 2, "CCC");
    grid.insert_lines(1, 1, 1, Style::default());
    assert_eq!(get_row_text(&grid, 0), "AAA"); // above the band, untouched
    assert_eq!(get_row_text(&grid, 1), "   "); // the band's one row is blanked
    assert_eq!(get_row_text(&grid, 2), "CCC"); // below the band, untouched
}

#[test]
fn from_rows_with_metadata_pads_short_rows_with_the_fill_style() {
    let fill_style = build_background_style(Color::Indexed(4));
    let grid = build_grid_from_rows(vec![build_line_cells("x")], 3, fill_style);
    // The base char keeps its own (default) style; the two padded cells carry the fill_style.
    assert_eq!(grid.get_cell(0, 0).unwrap().get_style(), Style::default());
    assert_eq!(grid.get_cell(0, 1).unwrap().get_style(), fill_style);
    assert_eq!(grid.get_cell(0, 2).unwrap().get_style(), fill_style);
}

#[test]
fn row_ends_travel_with_scrolled_rows() {
    let mut grid = Grid::build_blank(3, 4, Style::default());
    grid.set_row_end(1, RowEnd::Soft);
    // Scroll the whole grid up one line: old row 1 lands on row 0 with its
    // continuation state; the fresh bottom row is a hard end.
    grid.delete_lines(0, 2, 1, Style::default());
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);
    assert_eq!(grid.get_row_end(2), RowEnd::Hard);
}

#[test]
fn delete_lines_breaks_the_continuation_above_the_band() {
    let mut grid = Grid::build_blank(3, 4, Style::default());
    grid.set_row_end(0, RowEnd::Soft); // row 0 wrapped into row 1
    grid.delete_lines(1, 2, 1, Style::default());
    // Row 0's continuation row is gone: the wrap no longer holds.
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
}

#[test]
fn insert_lines_breaks_continuations_at_the_band_edges() {
    let mut grid = Grid::build_blank(3, 4, Style::default());
    grid.set_row_end(0, RowEnd::Soft);
    grid.set_row_end(1, RowEnd::Soft);
    grid.insert_lines(1, 2, 1, Style::default());
    // Row 0 precedes an inserted blank; the row shifted to the band's bottom
    // precedes a row it never wrapped into.
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
    assert_eq!(grid.get_row_end(2), RowEnd::Hard);
}

#[test]
fn tail_edits_reset_the_row_end() {
    let mut grid = Grid::build_blank(1, 4, Style::default());

    grid.set_row_end(0, RowEnd::Soft);
    grid.clear_line(0, 2, 4, Style::default()); // reaches the last column
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);

    grid.set_row_end(0, RowEnd::Soft);
    grid.clear_line(0, 0, 2, Style::default()); // stops short of it
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);

    grid.insert_cells_in_columns(0, 1, 3, 1, Style::default()); // shifts the tail
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);

    grid.set_row_end(0, RowEnd::Soft);
    grid.delete_cells_in_columns(0, 1, 3, 1, Style::default()); // shifts the tail
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
}

#[test]
fn row_end_out_of_bounds_reads_hard_and_ignores_writes() {
    let mut grid = Grid::build_blank(2, 2, Style::default());
    assert_eq!(grid.get_row_end(9), RowEnd::Hard);
    grid.set_row_end(9, RowEnd::Soft); // no-op, no panic
    assert_eq!(grid.get_row_end(9), RowEnd::Hard);
}

#[test]
fn prompt_marks_travel_with_scrolled_rows() {
    let mut grid = Grid::build_blank(3, 4, Style::default());
    grid.set_prompt_mark(1, true);

    grid.delete_lines(0, 2, 1, Style::default());

    assert!(grid.has_prompt_mark(0));
    assert!(!grid.has_prompt_mark(2));
}

#[test]
fn prompt_marks_travel_with_inserted_rows_and_cell_edits() {
    let mut grid = Grid::build_blank(3, 4, Style::default());
    grid.set_prompt_mark(1, true);

    grid.insert_lines(1, 2, 1, Style::default());
    grid.clear_line(2, 0, 4, Style::default());

    assert!(!grid.has_prompt_mark(1));
    assert!(grid.has_prompt_mark(2));
}

#[test]
fn serialized_grid_state_round_trips_row_metadata() {
    let mut grid = Grid::build_blank(2, 2, Style::default());
    grid.set_row_end(0, RowEnd::Soft);
    grid.set_prompt_mark(0, true);

    let serialized_grid = serde_json::to_value(&grid).expect("grid serializes");
    let restored_grid: Grid = serde_json::from_value(serialized_grid).expect("grid deserializes");

    assert_eq!(restored_grid.get_row_end(0), RowEnd::Soft);
    assert!(restored_grid.has_prompt_mark(0));
}

#[test]
fn content_cell_count_of_an_empty_row_is_zero() {
    assert_eq!(count_row_content_cells(&[]), 0);
}

#[test]
fn content_cell_count_of_an_all_blank_row_is_zero() {
    assert_eq!(count_row_content_cells(&vec![Cell::build_blank(); 4]), 0);
}

#[test]
fn content_cell_count_stops_after_the_last_non_default_cell() {
    let mut row_cells = build_line_cells("ab");
    row_cells.resize(6, Cell::build_blank());
    assert_eq!(count_row_content_cells(&row_cells), 2);
}

#[test]
fn content_cell_count_includes_a_styled_blank() {
    let mut row_cells = build_line_cells("a");
    row_cells.push(Cell::build_blank_with_style(build_background_style(
        Color::Indexed(1),
    )));
    row_cells.resize(6, Cell::build_blank());
    assert_eq!(count_row_content_cells(&row_cells), 2);
}

#[test]
fn content_cell_count_includes_a_wide_glyph_continuation_cell() {
    let mut row_cells = vec![
        Cell::from_character('漢', 2, Style::default()),
        Cell::from_character(' ', 0, Style::default()),
    ];
    row_cells.resize(6, Cell::build_blank());
    assert_eq!(count_row_content_cells(&row_cells), 2);
}

#[test]
fn content_cell_count_includes_a_blank_with_a_combining_mark() {
    let mut marked_cell = Cell::build_blank();
    marked_cell.push_combining('\u{0301}');
    let row_cells = vec![marked_cell, Cell::build_blank(), Cell::build_blank()];
    assert_eq!(count_row_content_cells(&row_cells), 1);
}

#[test]
fn from_rows_with_metadata_keeps_each_row_metadata_and_normalizes_column_count() {
    let grid = Grid::from_rows_with_metadata(
        vec![
            (
                build_line_cells("ab"),
                RowMetadata {
                    row_end: RowEnd::Soft,
                    has_prompt_mark: true,
                },
            ),
            (
                build_line_cells("abcd"),
                RowMetadata {
                    row_end: RowEnd::SoftWide,
                    has_prompt_mark: false,
                },
            ),
        ],
        3,
        Style::default(),
    );
    assert_eq!(grid.get_grid_dimensions(), (2, 3));
    assert_eq!(get_row_text(&grid, 0), "ab ");
    assert_eq!(get_row_text(&grid, 1), "abc");
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);
    assert!(grid.has_prompt_mark(0));
    assert_eq!(grid.get_row_end(1), RowEnd::SoftWide);
    assert!(!grid.has_prompt_mark(1));
}

#[test]
fn from_rows_with_metadata_of_no_rows_is_an_empty_grid() {
    let grid = build_grid_from_rows(Vec::new(), 3, Style::default());
    assert_eq!(grid.get_grid_dimensions(), (0, 0));
    assert_eq!(grid.list_row_cells().len(), 0);
}

#[test]
fn from_rows_with_metadata_at_zero_columns_empties_every_row() {
    let grid = build_grid_from_rows(vec![build_line_cells("ab")], 0, Style::default());
    assert_eq!(grid.get_grid_dimensions(), (1, 0));
    assert_eq!(
        grid.list_row_cells().collect::<Vec<_>>(),
        vec![&[] as &[Cell]]
    );
}

#[test]
fn row_end_and_prompt_mark_on_an_empty_grid_read_as_defaults() {
    let mut grid = build_default_grid(0, 0);
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
    assert!(!grid.has_prompt_mark(0));
    grid.set_row_end(0, RowEnd::Soft);
    grid.set_prompt_mark(0, true);
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
    assert!(!grid.has_prompt_mark(0));
}

#[test]
fn prompt_mark_out_of_bounds_reads_false_and_ignores_writes() {
    let mut grid = Grid::build_blank(2, 2, Style::default());
    assert!(!grid.has_prompt_mark(2));
    grid.set_prompt_mark(2, true);
    assert!(!grid.has_prompt_mark(2));
    grid.set_prompt_mark(1, true);
    grid.set_prompt_mark(1, false);
    assert!(!grid.has_prompt_mark(1));
}

#[test]
fn clear_line_starting_past_the_row_leaves_the_row_end_alone() {
    let mut grid = Grid::build_blank(1, 4, Style::default());
    write_row(&mut grid, 0, "abcd");
    grid.set_row_end(0, RowEnd::Soft);
    grid.clear_line(0, 4, 9, Style::default()); // first column equals the column count
    assert_eq!(get_row_text(&grid, 0), "abcd");
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);
}

#[test]
fn clear_line_of_only_the_last_column_breaks_the_row_end() {
    let mut grid = Grid::build_blank(1, 4, Style::default());
    write_row(&mut grid, 0, "abcd");
    grid.set_row_end(0, RowEnd::Soft);
    grid.clear_line(0, 3, 4, Style::default());
    assert_eq!(get_row_text(&grid, 0), "abc ");
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
}

#[test]
fn clear_line_on_a_zero_column_grid_is_a_no_op() {
    let mut grid = build_default_grid(1, 0);
    grid.clear_line(0, 0, 0, Style::default());
    assert_eq!(grid.get_grid_dimensions(), (1, 0));
    assert_eq!(grid.get_row_end(0), RowEnd::Hard);
}

#[test]
fn delete_lines_with_a_zero_count_moves_nothing_and_keeps_row_ends() {
    let mut grid = build_default_grid(3, 2);
    write_row(&mut grid, 0, "AA");
    write_row(&mut grid, 1, "BB");
    write_row(&mut grid, 2, "CC");
    grid.set_row_end(0, RowEnd::Soft);
    grid.set_row_end(2, RowEnd::Soft);
    grid.delete_lines(1, 2, 0, Style::default());
    assert_eq!(get_row_text(&grid, 0), "AA");
    assert_eq!(get_row_text(&grid, 1), "BB");
    assert_eq!(get_row_text(&grid, 2), "CC");
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);
    assert_eq!(grid.get_row_end(2), RowEnd::Soft);
}

#[test]
fn delete_cells_at_the_last_column_blanks_only_that_cell() {
    let mut grid = build_default_grid(1, 4);
    write_row(&mut grid, 0, "abcd");
    grid.delete_cells_in_columns(0, 3, 3, 1, Style::default());
    assert_eq!(get_row_text(&grid, 0), "abc ");
    assert_eq!(grid.get_grid_dimensions(), (1, 4));
}

#[test]
fn delete_cells_out_of_bounds_is_a_no_op() {
    let mut grid = build_default_grid(2, 3);
    write_row(&mut grid, 0, "xyz");
    grid.set_row_end(0, RowEnd::Soft);
    grid.delete_cells_in_columns(9, 0, 2, 1, Style::default()); // row is out of range
    grid.delete_cells_in_columns(0, 3, 2, 1, Style::default()); // column index equals the column count
    assert_eq!(get_row_text(&grid, 0), "xyz");
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);
}

#[test]
fn a_cell_with_combining_marks_round_trips_through_serde() {
    let mut cell = Cell::from_character('e', 1, build_background_style(Color::Indexed(5)));
    cell.push_combining('\u{0301}');
    cell.push_combining('\u{0308}');
    let serialized_cell = serde_json::to_value(&cell).expect("cell serializes");
    let restored_cell: Cell = serde_json::from_value(serialized_cell).expect("cell deserializes");
    assert_eq!(restored_cell, cell);
    assert_eq!(
        restored_cell.list_combining_characters(),
        &['\u{0301}', '\u{0308}']
    );
}

#[test]
fn serialized_grid_without_row_metadata_is_refused() {
    let grid = Grid::build_blank(2, 2, Style::default());
    let mut serialized_grid = serde_json::to_value(&grid).expect("grid serializes");
    serialized_grid["rows"][0]
        .as_object_mut()
        .expect("a stored row is an object")
        .remove("row_metadata")
        .expect("current metadata exists");

    let grid_deserialization_error =
        serde_json::from_value::<Grid>(serialized_grid).expect_err("row metadata is required");

    assert_eq!(
        grid_deserialization_error.to_string(),
        "missing field `row_metadata`"
    );
}

#[test]
fn serialized_grid_with_rows_different_in_length_is_rejected() {
    // Every row carries the same number of cells.
    let grid = Grid::build_blank(2, 3, Style::default());
    let mut serialized_grid = serde_json::to_value(&grid).expect("grid serializes");
    serialized_grid["rows"][1] = serde_json::to_value(Grid::build_blank(1, 1, Style::default()))
        .expect("grid serializes")["rows"][0]
        .clone();

    let grid_deserialization_error =
        serde_json::from_value::<Grid>(serialized_grid).expect_err("ragged rows are refused");

    assert_eq!(
        grid_deserialization_error.to_string(),
        "grid rows differ in length"
    );
}

#[test]
fn a_format_4_grid_row_reads_up_to_65535_cells_and_refuses_one_more() {
    let build_stored_grid = |cell_count: usize| {
        serde_json::json!({
            "rows": [vec![Cell::build_blank(); cell_count]],
            "row_metadata": [RowMetadata::default()],
        })
    };

    let read_grid = serde_json::from_value::<CellRowGrid>(build_stored_grid(65_535))
        .expect("a row of 65 535 cells reads")
        .0;
    let grid_read_error = serde_json::from_value::<CellRowGrid>(build_stored_grid(65_536))
        .map(|cell_row_grid| cell_row_grid.0)
        .expect_err("a row of 65 536 cells is refused");

    assert_eq!(read_grid.get_grid_dimensions(), (1, 65_535));
    assert_eq!(
        grid_read_error.to_string(),
        "a grid row holds more than 65 535 cells"
    );
}

#[test]
fn insert_lines_with_a_zero_count_moves_nothing_and_keeps_row_ends() {
    // Nothing slides, so no row starts preceding a row it never wrapped into.
    let mut grid = build_default_grid(3, 2);
    write_row(&mut grid, 0, "AA");
    write_row(&mut grid, 1, "BB");
    write_row(&mut grid, 2, "CC");
    grid.set_row_end(0, RowEnd::Soft);
    grid.set_row_end(2, RowEnd::Soft);

    grid.insert_lines(1, 2, 0, Style::default());

    assert_eq!(get_row_text(&grid, 1), "BB");
    assert_eq!(grid.get_row_end(0), RowEnd::Soft);
    assert_eq!(grid.get_row_end(2), RowEnd::Soft);
}

#[test]
fn delete_lines_in_columns_with_a_zero_count_moves_nothing() {
    let mut grid = build_default_grid(3, 3);
    write_row(&mut grid, 0, "AAA");
    write_row(&mut grid, 1, "BBB");
    write_row(&mut grid, 2, "CCC");

    grid.delete_lines_in_columns(0, 2, 0, 1, 1, Style::default());

    assert_eq!(get_row_text(&grid, 0), "AAA");
    assert_eq!(get_row_text(&grid, 1), "BBB");
    assert_eq!(get_row_text(&grid, 2), "CCC");
}

#[test]
fn insert_lines_in_columns_with_a_zero_count_moves_nothing() {
    let mut grid = build_default_grid(3, 3);
    write_row(&mut grid, 0, "AAA");
    write_row(&mut grid, 1, "BBB");
    write_row(&mut grid, 2, "CCC");

    grid.insert_lines_in_columns(0, 2, 0, 1, 1, Style::default());

    assert_eq!(get_row_text(&grid, 0), "AAA");
    assert_eq!(get_row_text(&grid, 1), "BBB");
    assert_eq!(get_row_text(&grid, 2), "CCC");
}

#[test]
fn row_metadata_reads_both_facts_at_once_and_defaults_out_of_bounds() {
    let mut grid = Grid::build_blank(2, 2, Style::default());
    grid.set_row_end(0, RowEnd::Soft);
    grid.set_prompt_mark(0, true);

    assert_eq!(
        grid.get_row_metadata(0),
        RowMetadata {
            row_end: RowEnd::Soft,
            has_prompt_mark: true
        }
    );
    assert_eq!(grid.get_row_metadata(1), RowMetadata::default());
    assert_eq!(grid.get_row_metadata(9), RowMetadata::default());
}

#[test]
fn a_row_gives_the_same_snapshot_until_something_changes_it() {
    let mut grid = build_grid_from_rows(
        vec![build_line_cells("ab"), build_line_cells("cd")],
        2,
        Style::default(),
    );
    let first_row_snapshot = grid.get_row_snapshot(0).expect("row 0 exists");
    let second_row_snapshot = grid.get_row_snapshot(1).expect("row 1 exists");
    assert!(Arc::ptr_eq(
        &first_row_snapshot,
        &grid.get_row_snapshot(0).expect("row 0 exists")
    ));

    *grid.get_cell_mut(0, 1).expect("in bounds") = Cell::from_character('x', 1, Style::default());

    let changed_row_snapshot = grid.get_row_snapshot(0).expect("row 0 exists");
    assert!(!Arc::ptr_eq(&first_row_snapshot, &changed_row_snapshot));
    assert_eq!(
        changed_row_snapshot.decode_row_cells(),
        build_line_cells("ax")
    );
    assert!(Arc::ptr_eq(
        &second_row_snapshot,
        &grid.get_row_snapshot(1).expect("row 1 exists")
    ));
}

#[test]
fn setting_a_row_end_or_prompt_mark_it_already_has_keeps_its_snapshot() {
    let mut grid = build_default_grid(1, 2);
    let row_snapshot = grid.get_row_snapshot(0).expect("row 0 exists");

    grid.set_row_end(0, RowEnd::Hard);
    grid.set_prompt_mark(0, false);
    assert!(Arc::ptr_eq(
        &row_snapshot,
        &grid.get_row_snapshot(0).expect("row 0 exists")
    ));

    grid.set_row_end(0, RowEnd::Soft);
    let soft_row_snapshot = grid.get_row_snapshot(0).expect("row 0 exists");
    assert_eq!(soft_row_snapshot.get_row_metadata().row_end, RowEnd::Soft);

    grid.set_prompt_mark(0, true);
    assert_eq!(
        grid.get_row_snapshot(0)
            .expect("row 0 exists")
            .get_row_metadata(),
        RowMetadata {
            row_end: RowEnd::Soft,
            has_prompt_mark: true,
        }
    );
}

#[test]
fn taking_a_row_snapshot_hands_over_the_published_one() {
    let mut grid = build_grid_from_rows(vec![build_line_cells("ab")], 2, Style::default());
    let published_row_snapshot = grid.get_row_snapshot(0).expect("row 0 exists");

    let taken_row_snapshot = grid
        .take_row_snapshot(0, Vec::with_capacity(64))
        .expect("row 0 exists");

    assert!(Arc::ptr_eq(&published_row_snapshot, &taken_row_snapshot));
    assert!(!Arc::ptr_eq(
        &taken_row_snapshot,
        &grid.get_row_snapshot(0).expect("row 0 exists")
    ));
}

#[test]
fn taking_an_unpublished_row_snapshot_encodes_into_the_given_bytes() {
    let mut grid = build_grid_from_rows(vec![build_line_cells("ab")], 2, Style::default());
    let encoded_row_bytes = Vec::with_capacity(34);
    let buffer_address = encoded_row_bytes.as_ptr();

    let taken_row_snapshot = grid
        .take_row_snapshot(0, encoded_row_bytes)
        .expect("row 0 exists");

    assert_eq!(
        taken_row_snapshot.get_encoded_row_bytes().as_ptr(),
        buffer_address
    );
    assert_eq!(
        taken_row_snapshot.decode_row_cells(),
        build_line_cells("ab")
    );
    assert_eq!(grid.take_row_snapshot(1, Vec::new()), None);
}

#[test]
fn deleting_lines_moves_each_rows_snapshot_with_the_row() {
    let mut grid = build_grid_from_rows(
        vec![
            build_line_cells("a"),
            build_line_cells("b"),
            build_line_cells("c"),
        ],
        1,
        Style::default(),
    );
    let second_row_snapshot = grid.get_row_snapshot(1).expect("row 1 exists");
    let third_row_snapshot = grid.get_row_snapshot(2).expect("row 2 exists");

    grid.delete_lines(0, 2, 1, Style::default());

    assert!(Arc::ptr_eq(
        &second_row_snapshot,
        &grid.get_row_snapshot(0).expect("row 0 exists")
    ));
    assert!(Arc::ptr_eq(
        &third_row_snapshot,
        &grid.get_row_snapshot(1).expect("row 1 exists")
    ));
    assert_eq!(
        grid.get_row_cells(2).expect("row 2 exists"),
        [Cell::build_blank()]
    );
}

#[test]
fn clearing_to_the_row_end_gives_the_same_cells_in_either_fill_style() {
    let red_style = build_background_style(Color::Indexed(1));
    let mut grid = build_default_grid(1, 5);
    write_row(&mut grid, 0, "abc");

    grid.clear_line(0, 1, 5, red_style);
    let mut expected_row_cells = build_line_cells("a");
    expected_row_cells.extend(vec![Cell::build_blank_with_style(red_style); 4]);
    assert_eq!(
        grid.get_row_cells(0).expect("row 0 exists"),
        expected_row_cells
    );

    grid.clear_line(0, 3, 5, red_style);
    assert_eq!(
        grid.get_row_cells(0).expect("row 0 exists"),
        expected_row_cells
    );

    *grid.get_cell_mut(0, 2).expect("in bounds") = Cell::from_character('z', 1, Style::default());
    grid.clear_line(0, 0, 5, red_style);
    assert_eq!(
        grid.get_row_cells(0).expect("row 0 exists"),
        vec![Cell::build_blank_with_style(red_style); 5]
    );

    grid.clear_line(0, 0, 5, Style::default());
    assert_eq!(
        grid.get_row_cells(0).expect("row 0 exists"),
        vec![Cell::build_blank(); 5]
    );
    assert_eq!(
        grid.get_row_snapshot(0)
            .expect("row 0 exists")
            .decode_row_cells(),
        vec![Cell::build_blank(); 5]
    );
}

#[test]
fn a_row_counts_as_plain_text_only_while_every_cell_is_plain_ascii_in_one_style() {
    let mut red_style = Style::default();
    red_style.set_foreground_color(Color::Indexed(1));
    let mut grid_row = GridRow::from_blank(4, Style::default());
    assert_eq!(grid_row.plain_row_style, Some(Style::default()));

    grid_row.write_ascii_cells(1, b"ab", Style::default());
    assert_eq!(grid_row.plain_row_style, Some(Style::default()));

    grid_row.write_ascii_cells(0, b"c", red_style);
    assert_eq!(grid_row.plain_row_style, None);

    grid_row.write_ascii_cells(0, b"wxyz", red_style);
    assert_eq!(grid_row.plain_row_style, Some(red_style));

    grid_row.fill_with_blank(2..4, red_style);
    assert_eq!(grid_row.plain_row_style, Some(red_style));

    grid_row.fill_with_blank(0..1, Style::default());
    assert_eq!(grid_row.plain_row_style, None);

    grid_row.reset_to_blank(Style::default());
    assert_eq!(grid_row.plain_row_style, Some(Style::default()));

    grid_row.get_cells_mut(0..1)[0] = Cell::from_character('a', 1, Style::default());
    assert_eq!(grid_row.plain_row_style, None);

    let row_cells = vec![Cell::build_blank(); 4];
    assert_eq!(
        GridRow::from_cells(row_cells, RowMetadata::default()).plain_row_style,
        None
    );
}

/// The text of every row of `grid`, top to bottom.
fn list_row_texts(grid: &Grid) -> Vec<String> {
    let (row_count, _) = grid.get_grid_dimensions();
    (0..row_count)
        .map(|row_index| get_row_text(grid, row_index))
        .collect()
}

#[test]
fn a_row_snapshot_encodes_the_same_bytes_from_written_cells_as_from_the_whole_row() {
    let mut grid = build_default_grid(2, 8);
    write_row(&mut grid, 0, "ab");
    write_row(&mut grid, 1, "cd");
    grid.clear_line(1, 4, 8, build_background_style(Color::Indexed(1)));
    for row_index in 0..2 {
        let whole_row_snapshot = RowSnapshot::from_row_cells(
            grid.get_row_cells(row_index).expect("in bounds"),
            grid.get_row_metadata(row_index),
            Vec::new(),
        );
        assert_eq!(
            grid.get_row_snapshot(row_index)
                .expect("in bounds")
                .get_encoded_row_bytes(),
            whole_row_snapshot.get_encoded_row_bytes(),
            "row {row_index}"
        );
    }
}

#[test]
fn region_scrolls_after_full_grid_scrolls_keep_every_row_in_order() {
    let mut grid = build_default_grid(5, 1);
    for (row_index, row_text) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
        write_row(&mut grid, row_index as u16, row_text);
    }

    grid.delete_lines(0, 4, 2, Style::default());
    assert_eq!(list_row_texts(&grid), ["c", "d", "e", " ", " "]);

    write_row(&mut grid, 3, "f");
    write_row(&mut grid, 4, "g");
    grid.delete_lines(1, 3, 1, Style::default());
    assert_eq!(list_row_texts(&grid), ["c", "e", "f", " ", "g"]);

    grid.insert_lines(0, 4, 1, Style::default());
    assert_eq!(list_row_texts(&grid), [" ", "c", "e", "f", " "]);

    grid.insert_lines(2, 3, 1, Style::default());
    assert_eq!(list_row_texts(&grid), [" ", "c", " ", "e", " "]);
}

#[test]
fn row_image_cells_read_the_same_before_and_after_the_row_keeps_a_snapshot() {
    let fragment_cell = build_fragment_cell(9);
    let mut grid = build_default_grid(3, 6);
    write_row(&mut grid, 1, "text");
    *grid.get_cell_mut(2, 3).expect("in bounds") = fragment_cell.clone();
    let fragment_cell_extra = fragment_cell
        .get_image_cell_extra()
        .expect("a fragment cell carries image data");
    let expected_image_cell_extras: Vec<Vec<(u16, &CellExtra)>> =
        vec![Vec::new(), Vec::new(), vec![(3, fragment_cell_extra)]];

    let image_cell_extras_before_snapshot: Vec<Vec<(u16, &CellExtra)>> =
        grid.list_row_image_cell_extras().collect();
    assert_eq!(
        image_cell_extras_before_snapshot,
        expected_image_cell_extras
    );

    assert_eq!(grid.list_row_snapshots().count(), 3);
    let image_cell_extras_after_snapshot: Vec<Vec<(u16, &CellExtra)>> =
        grid.list_row_image_cell_extras().collect();
    assert_eq!(image_cell_extras_after_snapshot, expected_image_cell_extras);
}
