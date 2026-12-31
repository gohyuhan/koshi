//! Tests of the motion clock and of the slide of a whole layout.

use koshi_core::geometry::SplitDirection;
use koshi_core::ids::{PaneId, TabId};
use koshi_layout::mode::LayoutMode;
use koshi_layout::solver::{solve_layout_with_sizing, PaneSizing};
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_renderer::snapshot::{LayoutAreaSnapshot, PaneSlot, TabSnapshot};

use crate::terminal::interpolate_tab_snapshot;

use super::*;

/// A deterministic sequence of numbers (xorshift64).
struct SeededNumbers(u64);

impl SeededNumbers {
    /// The next number below `upper_bound`, which is not `0`.
    fn take_below(&mut self, upper_bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % upper_bound as u64) as usize
    }
}

/// A random split tree over `pane_ids` in a random order.
fn build_random_layout(numbers: &mut SeededNumbers, mut pane_ids: Vec<PaneId>) -> LayoutNode {
    for pane_index in (1..pane_ids.len()).rev() {
        pane_ids.swap(pane_index, numbers.take_below(pane_index + 1));
    }
    build_split(numbers, &pane_ids)
}

fn build_split(numbers: &mut SeededNumbers, pane_ids: &[PaneId]) -> LayoutNode {
    if let [pane_id] = pane_ids {
        return LayoutNode::Pane(*pane_id);
    }
    let (first_pane_ids, last_pane_ids) =
        pane_ids.split_at(1 + numbers.take_below(pane_ids.len() - 1));
    let direction = if numbers.take_below(2) == 0 {
        SplitDirection::Horizontal
    } else {
        SplitDirection::Vertical
    };
    LayoutNode::Split(SplitNode::with_equal_weights(
        direction,
        vec![
            build_split(numbers, first_pane_ids),
            build_split(numbers, last_pane_ids),
        ],
    ))
}

/// The tab that draws `layout_tree` over `tab_size`, each pane with a
/// one-cell border.
fn build_tab_snapshot(
    tab_id: TabId,
    layout_tree: &LayoutNode,
    tab_size: Size,
    gap_cell_count: u16,
) -> TabSnapshot {
    let pane_sizing = PaneSizing {
        gap_cell_count,
        ..PaneSizing::default()
    };
    let layout_solve = solve_layout_with_sizing(
        layout_tree,
        Rect::from_size_at_origin(tab_size),
        pane_sizing,
    );
    TabSnapshot {
        tab_id,
        tab_name: "shell".to_string(),
        layout_area: LayoutAreaSnapshot {
            solved_size: tab_size,
            pane_slots: layout_solve
                .pane_rects
                .iter()
                .map(|&(pane_id, outer_rect)| PaneSlot {
                    pane_id,
                    outer_rect,
                    content_rect: (outer_rect.size.column_count >= 3
                        && outer_rect.size.row_count >= 3)
                        .then(|| {
                            Rect::from_origin_and_size(
                                Point {
                                    column: outer_rect.origin.column + 1,
                                    row: outer_rect.origin.row + 1,
                                },
                                Size {
                                    column_count: outer_rect.size.column_count - 2,
                                    row_count: outer_rect.size.row_count - 2,
                                },
                            )
                        }),
                    is_visible: true,
                    is_suppressed: false,
                })
                .collect(),
            stack_headers: layout_solve.stack_headers,
            layout_mode: LayoutMode::Tiled,
            is_every_pane_suppressed: layout_solve.is_every_pane_suppressed,
            gap_cell_count,
        },
        last_pane_placement: None,
    }
}

fn get_end_column(rect: Rect) -> u16 {
    rect.origin.column + rect.size.column_count
}

fn get_end_row(rect: Rect) -> u16 {
    rect.origin.row + rect.size.row_count
}

/// Each drawn progress of a slide at 10, 30, 60 and 120 frames per second, and
/// every thousandth of the slide.
fn list_drawn_progresses() -> Vec<f32> {
    let started_at = Instant::now();
    let frame_progresses = [10_u32, 30, 60, 120].into_iter().flat_map(|frame_rate| {
        let frame_interval = Duration::from_secs(1) / frame_rate;
        (0..).map_while(move |frame_index| {
            let elapsed_duration = frame_interval * frame_index;
            (elapsed_duration < SLIDE_DURATION).then(|| {
                compute_motion_progress(started_at, SLIDE_DURATION, started_at + elapsed_duration)
            })
        })
    });
    frame_progresses
        .chain((0..=1000_u16).map(|step| f32::from(step) / 1000.0))
        .collect()
}

#[test]
fn a_slide_between_random_layouts_keeps_shared_edges_order_and_borders_at_every_step() {
    let mut numbers = SeededNumbers(0x5eed_1234_abcd_0001);
    let drawn_progresses = list_drawn_progresses();
    for layout_index in 0..300 {
        let pane_ids: Vec<PaneId> = (0..2 + numbers.take_below(5))
            .map(|_| PaneId::new())
            .collect();
        let tab_id = TabId::new();
        let tab_size = [(40_u16, 12_u16), (80, 24), (200, 50)][layout_index % 3];
        let tab_size = Size {
            column_count: tab_size.0,
            row_count: tab_size.1,
        };
        let gap_cell_count = (layout_index % 2) as u16;
        let from_tab_snapshot = build_tab_snapshot(
            tab_id,
            &build_random_layout(&mut numbers, pane_ids.clone()),
            tab_size,
            gap_cell_count,
        );
        let to_tab_snapshot = build_tab_snapshot(
            tab_id,
            &build_random_layout(&mut numbers, pane_ids.clone()),
            tab_size,
            gap_cell_count,
        );
        // The rects of the panes that slide, at both ends.
        let sliding_panes: Vec<(PaneId, Rect, Rect)> = to_tab_snapshot
            .layout_area
            .pane_slots
            .iter()
            .filter(|to_slot| to_slot.content_rect.is_some())
            .filter_map(|to_slot| {
                let from_slot = from_tab_snapshot
                    .layout_area
                    .pane_slots
                    .iter()
                    .find(|from_slot| from_slot.pane_id == to_slot.pane_id)?;
                from_slot.content_rect?;
                Some((to_slot.pane_id, from_slot.outer_rect, to_slot.outer_rect))
            })
            .collect();
        for &progress in &drawn_progresses {
            let drawn_tab_snapshot =
                interpolate_tab_snapshot(&from_tab_snapshot, &to_tab_snapshot, progress);
            let find_drawn_slot = |pane_id: PaneId| {
                drawn_tab_snapshot
                    .layout_area
                    .pane_slots
                    .iter()
                    .find(|pane_slot| pane_slot.pane_id == pane_id)
                    .expect("the pane stays in the drawn tab")
            };
            for &(first_pane_id, first_from, first_to) in &sliding_panes {
                let first_slot = find_drawn_slot(first_pane_id);
                let first = first_slot.outer_rect;
                let content = first_slot.content_rect.expect("a sliding pane has content");
                assert_eq!(
                    (content.size.column_count, content.size.row_count,),
                    (
                        first.size.column_count.saturating_sub(2),
                        first.size.row_count.saturating_sub(2),
                    ),
                    "the border stays one cell thick: layout {layout_index} at {progress}"
                );
                for &(second_pane_id, second_from, second_to) in &sliding_panes {
                    let second = find_drawn_slot(second_pane_id).outer_rect;
                    let is_left_of =
                        |first: Rect, second: Rect| get_end_column(first) <= second.origin.column;
                    let is_above =
                        |first: Rect, second: Rect| get_end_row(first) <= second.origin.row;
                    let is_beside = |first: Rect, second: Rect| {
                        get_end_column(first) + gap_cell_count == second.origin.column
                    };
                    let is_stacked_on = |first: Rect, second: Rect| {
                        get_end_row(first) + gap_cell_count == second.origin.row
                    };
                    if is_left_of(first_from, second_from) && is_left_of(first_to, second_to) {
                        assert!(is_left_of(first, second), "{layout_index} at {progress}");
                    }
                    if is_above(first_from, second_from) && is_above(first_to, second_to) {
                        assert!(is_above(first, second), "{layout_index} at {progress}");
                    }
                    if is_beside(first_from, second_from) && is_beside(first_to, second_to) {
                        assert!(is_beside(first, second), "{layout_index} at {progress}");
                    }
                    if is_stacked_on(first_from, second_from) && is_stacked_on(first_to, second_to)
                    {
                        assert!(is_stacked_on(first, second), "{layout_index} at {progress}");
                    }
                }
            }
        }
        for (progress, end_tab_snapshot) in [(0.0, &from_tab_snapshot), (1.0, &to_tab_snapshot)] {
            let drawn_tab_snapshot =
                interpolate_tab_snapshot(&from_tab_snapshot, &to_tab_snapshot, progress);
            for &(pane_id, _, _) in &sliding_panes {
                let find_outer_rect = |tab_snapshot: &TabSnapshot| {
                    tab_snapshot
                        .layout_area
                        .pane_slots
                        .iter()
                        .find(|pane_slot| pane_slot.pane_id == pane_id)
                        .map(|pane_slot| pane_slot.outer_rect)
                };
                assert_eq!(
                    find_outer_rect(&drawn_tab_snapshot),
                    find_outer_rect(end_tab_snapshot)
                );
            }
        }
    }
}

#[test]
fn a_motion_eases_out_over_its_duration_and_ends_at_once_with_no_duration() {
    let started_at = Instant::now();
    let duration = Duration::from_millis(160);
    let progress_after = |elapsed_ms| {
        compute_motion_progress(
            started_at,
            duration,
            started_at + Duration::from_millis(elapsed_ms),
        )
    };

    assert_eq!(
        [0, 80, 160, 400].map(progress_after),
        [0.0, 0.875, 1.0, 1.0]
    );
    assert_eq!(
        compute_motion_progress(started_at, Duration::ZERO, started_at),
        1.0
    );
}

#[test]
fn a_motion_is_drawn_next_after_one_frame_interval_or_at_its_end() {
    let started_at = Instant::now();
    let wakeup_after = |elapsed_ms| {
        compute_next_motion_wakeup(
            started_at,
            SLIDE_DURATION,
            started_at + Duration::from_millis(elapsed_ms),
            Duration::from_millis(33),
        )
    };

    assert_eq!(
        [0, 150, 160, 400].map(wakeup_after),
        [33, 10, 0, 0].map(Duration::from_millis)
    );
}

#[test]
fn a_coordinate_keeps_its_distance_and_order_at_every_progress() {
    for progress in list_drawn_progresses() {
        for from_coordinate in (0..400_u16).step_by(7) {
            for to_coordinate in (0..400_u16).step_by(11) {
                let drawn = interpolate_coordinate(from_coordinate, to_coordinate, progress);
                assert_eq!(
                    interpolate_coordinate(from_coordinate + 3, to_coordinate + 3, progress),
                    drawn + 3
                );
                assert!(
                    interpolate_coordinate(from_coordinate + 1, to_coordinate, progress) >= drawn
                );
                assert!(
                    interpolate_coordinate(from_coordinate, to_coordinate + 1, progress) >= drawn
                );
            }
        }
    }
    assert_eq!(interpolate_coordinate(0, u16::MAX, 2.0), u16::MAX);
    assert_eq!(interpolate_coordinate(u16::MAX, 0, -1.0), u16::MAX);
}

#[test]
fn a_box_halfway_between_two_boxes_takes_each_edge_halfway() {
    let build_rect = |column, row, column_count, row_count| {
        Rect::from_origin_and_size(
            Point { column, row },
            Size {
                column_count,
                row_count,
            },
        )
    };

    // Edges 0..5 and 8..19: halfway the left edge is 4 and the right edge 12.
    assert_eq!(
        interpolate_rect(build_rect(0, 0, 5, 5), build_rect(8, 1, 11, 4), 0.5),
        build_rect(4, 1, 8, 4)
    );
}
