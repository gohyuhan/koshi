//! Where the pane button strip fits.

use super::*;

fn build_pane_area(column_count: u16) -> RatatuiRect {
    RatatuiRect::new(0, 0, column_count, 6)
}

fn find_strip_column(
    column_count: u16,
    chip_start_column: Option<u16>,
    is_zoomed: bool,
) -> Option<u16> {
    compute_pane_button_strip(
        build_pane_area(column_count),
        chip_start_column,
        is_zoomed,
        RatatuiRect::new(0, 0, 200, 50),
    )
    .map(|strip_area| strip_area.x)
}

#[test]
fn pane_button_strip_ends_before_the_corner_or_the_chips() {
    assert_eq!(find_strip_column(18, None, false), None);
    assert_eq!(find_strip_column(19, None, false), Some(7));
    assert_eq!(find_strip_column(40, None, false), Some(28));
    assert_eq!(find_strip_column(40, Some(35), false), Some(24));
    assert_eq!(find_strip_column(40, Some(17), false), None);
    assert_eq!(find_strip_column(32, None, true), None);
    assert_eq!(find_strip_column(33, None, true), Some(21));
}

#[test]
fn pane_button_strip_is_left_out_past_the_viewport() {
    let viewport_area = RatatuiRect::new(0, 0, 38, 6);
    assert_eq!(
        compute_pane_button_strip(build_pane_area(40), None, false, viewport_area),
        None
    );
    assert_eq!(
        compute_pane_button_strip(
            RatatuiRect::new(0, 6, 40, 6),
            None,
            false,
            RatatuiRect::new(0, 0, 80, 6)
        ),
        None
    );
}

#[test]
fn a_zoomed_pane_gets_the_unzoom_button_in_place_of_zoom() {
    assert_eq!(
        list_pane_buttons(false).map(PaneButton::get_mark_text),
        ["│", "─", "⧉", "□", "✕"]
    );
    assert_eq!(list_pane_buttons(false)[3], PaneButton::Zoom);
    assert_eq!(list_pane_buttons(true)[3], PaneButton::Unzoom);
}
