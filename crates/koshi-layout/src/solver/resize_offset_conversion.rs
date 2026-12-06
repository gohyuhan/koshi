//! Rewrites the resize offsets of a layout tree between whole cells and parts
//! per million of a split's available cells.
//!
//! Format 5 and older store each offset as a cell count. Format 4 and older
//! apply it before the `preferred` targets; format 5 applies it after them.
//! Format 6 stores each offset in parts per million of the split's available
//! cells and applies it after the `preferred` targets.

use std::collections::HashMap;

use koshi_core::geometry::{Rect, Size, SplitDirection};
use koshi_core::ids::PaneId;
use koshi_core::process::PtySize;

use super::{
    apply_preferred_cell_counts, apply_resize_offsets, clamp_cell_counts_to_floors,
    compute_directional_child_rects, compute_minimum_size, compute_share_cell_counts,
    compute_stacked_child_rects, distribute_axis_cells, get_preferred_cell_count, is_flexible,
    list_kept_children, repair_cell_count_sum, solve_layout_with_sizing,
    split_axis_and_cross_cell_counts, PaneSizing,
};
use crate::content::list_content_rects;
use crate::size::{compute_resize_offset_parts_per_million, SizeWeight};
use crate::tree::{LayoutNode, SplitNode};

/// The weights of `split` with each child's stored cell count replaced by its
/// share at the cell count the split gives that child, taken from
/// `split_rect`, one weight per child.
fn compute_share_weights(
    split: &SplitNode,
    split_rect: Rect,
    pane_sizing: PaneSizing,
) -> Vec<SizeWeight> {
    let mut share_weights = split.weights.clone();
    share_weights.resize(split.children.len(), SizeWeight::default());
    let split_axis_cell_count = match split.direction {
        SplitDirection::Horizontal => split_rect.size.column_count,
        _ => split_rect.size.row_count,
    };
    let gap_cell_total = pane_sizing
        .gap_cell_count
        .saturating_mul(split.children.len().saturating_sub(1) as u16);
    let all_children_cell_count = split_axis_cell_count.saturating_sub(gap_cell_total);
    let kept_children = list_kept_children(split, split_rect, pane_sizing);
    for (child_index, kept_weight) in share_weights.iter_mut().enumerate() {
        let available_cell_count = if kept_children
            .is_child_kept
            .get(child_index)
            .copied()
            .unwrap_or(false)
        {
            kept_children.shared_cell_count
        } else {
            all_children_cell_count
        };
        kept_weight.resize_offset_parts_per_million = compute_resize_offset_parts_per_million(
            i64::from(kept_weight.resize_offset_parts_per_million),
            available_cell_count,
        );
    }
    share_weights
}

/// Rewrite the resize offsets in `layout_tree`, in cells, from the earlier
/// solve to the current one. The earlier solve applies each offset before the
/// `preferred` targets; the current solve applies it after them.
/// `saved_tab_size` is the size the tab was last solved at, when the saved
/// session names it. `pty_size_by_pane_id` holds the terminal size each pane
/// was last drawn at.
///
/// If `saved_tab_size` is `Some`, each split is rewritten at the rect the
/// earlier solve gives it inside a rect of that size, as step 2 states, and
/// no pane size is read. Otherwise:
///
/// 1. The tab rect is measured from those sizes. A pane is its carried size
///    plus its one-cell border on each side. A horizontal or vertical split is
///    its children side by side along its axis, with the gap between each
///    pair. A stack is its shown member plus one header row for every other
///    member.
/// 2. Each split is rewritten at the rect the earlier solve gives it inside
///    the tab rect: each kept child's offset becomes the size the earlier
///    solve gave minus the size its share and its `preferred` target give.
/// 3. The rewritten tree is solved at the tab rect. When every pane the
///    measurement counted shows content of exactly its carried size, the
///    rewrite is kept: the tab solves to the sizes it was last drawn at.
///
/// Otherwise, and when the measurement finds no rect, the tree keeps its
/// values except one fold: in each horizontal and vertical split, the offset
/// of each child with a `preferred` target moves onto the trailing-most
/// flexible sibling. Every split then solves to the sizes the earlier solve
/// gives at any rect where no floor and no split edge limits a size.
///
/// 80 by 24 cells, a `preferred 20` pane beside a flexible one, offsets `+10`
/// and `-10`, carried sizes 18 by 22 and 58 by 22: the measured rect is 80 by
/// 24, the earlier solve gave 20 and 60 there, and both offsets become `0`.
pub fn convert_cell_resize_offsets_to_apply_after_preferred(
    layout_tree: &mut LayoutNode,
    saved_tab_size: Option<Size>,
    pty_size_by_pane_id: &HashMap<PaneId, PtySize>,
    pane_sizing: PaneSizing,
) {
    if let Some(saved_tab_size) = saved_tab_size {
        let tab_rect = Rect::from_size_at_origin(saved_tab_size);
        convert_cell_resize_offsets_at_rect(layout_tree, tab_rect, pane_sizing);
        convert_resize_cell_offsets_at_rect(layout_tree, tab_rect, pane_sizing);
        return;
    }
    let mut measured_pane_count: usize = 0;
    if let Some(tab_size) = measure_layout_size(
        layout_tree,
        pty_size_by_pane_id,
        pane_sizing.gap_cell_count,
        None,
        &mut measured_pane_count,
    ) {
        let tab_rect = Rect::from_size_at_origin(tab_size);
        let mut converted_layout_tree = layout_tree.clone();
        convert_cell_resize_offsets_at_rect(&mut converted_layout_tree, tab_rect, pane_sizing);
        convert_resize_cell_offsets_at_rect(&mut converted_layout_tree, tab_rect, pane_sizing);
        if is_every_carried_pane_size_preserved(
            &converted_layout_tree,
            tab_rect,
            pty_size_by_pane_id,
            measured_pane_count,
            pane_sizing,
        ) {
            *layout_tree = converted_layout_tree;
            return;
        }
    }
    fold_preferred_cell_resize_offsets(layout_tree);
    convert_resize_cell_offsets_to_parts_per_million(
        layout_tree,
        None,
        pty_size_by_pane_id,
        pane_sizing,
    );
}

/// Rewrite each resize offset in `layout_tree` from a cell count to parts per
/// million of the cells its split distributes. `saved_tab_size` is the size
/// the tab was last solved at, when the saved session names it.
/// `pty_size_by_pane_id` holds the terminal size each pane was last drawn at.
///
/// The tab rect has `saved_tab_size` when it is `Some`. Otherwise the tab
/// rect is measured from the pane sizes as
/// [`convert_cell_resize_offsets_to_apply_after_preferred`] measures it. A
/// shown pane with no carried size is measured at `pane_sizing.minimum_size`.
/// Each directional split converts its kept children's offsets at the count of
/// cells it distributes, then solves its children at the same rect and
/// converts each child subtree at the child's rect. A stacked split converts
/// every member subtree at the rect of the shown member.
pub fn convert_resize_cell_offsets_to_parts_per_million(
    layout_tree: &mut LayoutNode,
    saved_tab_size: Option<Size>,
    pty_size_by_pane_id: &HashMap<PaneId, PtySize>,
    pane_sizing: PaneSizing,
) {
    let tab_size = match saved_tab_size {
        Some(saved_tab_size) => saved_tab_size,
        None => {
            let mut measured_pane_count: usize = 0;
            measure_layout_size(
                layout_tree,
                pty_size_by_pane_id,
                pane_sizing.gap_cell_count,
                Some(pane_sizing.minimum_size),
                &mut measured_pane_count,
            )
            .unwrap_or_else(|| compute_minimum_layout_size(layout_tree, pane_sizing))
        }
    };
    convert_resize_cell_offsets_at_rect(
        layout_tree,
        Rect::from_size_at_origin(tab_size),
        pane_sizing,
    );
}

/// Rewrite each resize offset in `layout_tree` from a cell count to parts per
/// million of the cells its split distributes, at any split rect measured
/// from carried pane sizes.
///
/// A directional split converts each kept child's offset at the split's
/// available cell count, and each child the split does not keep at the cells
/// it would distribute with every child kept: the axis length less one gap
/// between each pair, at least 0. Each child subtree is then converted at the
/// rect the split gives it, or at the subtree's minimum-size rect when that
/// rect is empty. A stacked split converts every member at the shown member's
/// band, or at the member's minimum-size rect when the band or the member's
/// rect is empty. Every weight in the tree is converted once.
pub fn convert_resize_cell_offsets_at_rect(
    layout_tree: &mut LayoutNode,
    layout_rect: Rect,
    pane_sizing: PaneSizing,
) {
    let LayoutNode::Split(split) = layout_tree else {
        return;
    };
    match split.direction {
        SplitDirection::Horizontal | SplitDirection::Vertical => {
            if split.weights.len() < split.children.len() {
                split
                    .weights
                    .resize(split.children.len(), SizeWeight::default());
            }
            let split_axis_cell_count = match split.direction {
                SplitDirection::Horizontal => layout_rect.size.column_count,
                _ => layout_rect.size.row_count,
            };
            let gap_cell_total = pane_sizing
                .gap_cell_count
                .saturating_mul(split.children.len().saturating_sub(1) as u16);
            let all_children_cell_count = split_axis_cell_count.saturating_sub(gap_cell_total);
            let kept_children = list_kept_children(split, layout_rect, pane_sizing);
            for (child_index, &is_child_kept) in kept_children.is_child_kept.iter().enumerate() {
                let available_cell_count = if is_child_kept {
                    kept_children.shared_cell_count
                } else {
                    all_children_cell_count
                };
                let resize_offset_weight = &mut split.weights[child_index];
                resize_offset_weight.resize_offset_parts_per_million =
                    compute_resize_offset_parts_per_million(
                        i64::from(resize_offset_weight.resize_offset_parts_per_million),
                        available_cell_count,
                    );
            }
            let child_rects = compute_directional_child_rects(split, layout_rect, pane_sizing);
            for (child, child_rect) in split.children.iter_mut().zip(child_rects) {
                let subtree_rect = if child_rect.is_empty() {
                    Rect::from_size_at_origin(compute_minimum_layout_size(child, pane_sizing))
                } else {
                    child_rect
                };
                convert_resize_cell_offsets_at_rect(child, subtree_rect, pane_sizing);
            }
        }
        SplitDirection::Stacked => {
            let member_rects = compute_stacked_child_rects(split, layout_rect, pane_sizing);
            let shown_member_rect = member_rects.get(split.get_active_child_index()).copied();
            for (member, member_rect) in split.children.iter_mut().zip(member_rects) {
                let subtree_rect = match shown_member_rect {
                    Some(shown_member_rect)
                        if !shown_member_rect.is_empty() && !member_rect.is_empty() =>
                    {
                        shown_member_rect
                    }
                    _ => {
                        Rect::from_size_at_origin(compute_minimum_layout_size(member, pane_sizing))
                    }
                };
                convert_resize_cell_offsets_at_rect(member, subtree_rect, pane_sizing);
            }
        }
    }
}

/// The smallest terminal size `layout_node` fits in, as a [`Size`], for the
/// split rect a subtree gets when the tab has no room to show it.
fn compute_minimum_layout_size(layout_node: &LayoutNode, pane_sizing: PaneSizing) -> Size {
    let required_size = compute_minimum_size(layout_node, pane_sizing);
    Size {
        column_count: u16::try_from(required_size.column_count).unwrap_or(u16::MAX),
        row_count: u16::try_from(required_size.row_count).unwrap_or(u16::MAX),
    }
}

/// The size `layout_node` was last drawn at, measured from the carried size
/// of each pane it shows: a pane is its carried size plus its one-cell border
/// on each side; a horizontal or vertical split is its children placed side by
/// side along its axis with `gap_cell_count` cells between each pair, and its
/// last child's size across it; a stack is its shown member plus one header
/// row for every other member. A collapsed stack member is not measured. A
/// pane with no carried size is measured at `missing_pane_size`, or the
/// measurement is `None` when that is `None`. Adds one to
/// `measured_pane_count` for each pane measured.
///
/// `None` when a measured pane has no carried size and no
/// `missing_pane_size`, or a size passes `u16::MAX`. A split with no child
/// measures `0` by `0`.
///
/// A vertical split of carried sizes 9 by 1 and 9 by 2, beside a carried 9 by
/// 5 → 22 by 7.
fn measure_layout_size(
    layout_node: &LayoutNode,
    pty_size_by_pane_id: &HashMap<PaneId, PtySize>,
    gap_cell_count: u16,
    missing_pane_size: Option<Size>,
    measured_pane_count: &mut usize,
) -> Option<Size> {
    let split = match layout_node {
        LayoutNode::Pane(pane_id) => {
            let carried_pane_size = match pty_size_by_pane_id.get(pane_id) {
                Some(pty_size) => Size {
                    column_count: pty_size.column_count,
                    row_count: pty_size.row_count,
                },
                None => missing_pane_size?,
            };
            *measured_pane_count += 1;
            return Some(Size {
                column_count: carried_pane_size.column_count.checked_add(2)?,
                row_count: carried_pane_size.row_count.checked_add(2)?,
            });
        }
        LayoutNode::Split(split) => split,
    };
    if split.direction == SplitDirection::Stacked {
        let shown_member = split.children.get(split.get_active_child_index())?;
        let shown_member_size = measure_layout_size(
            shown_member,
            pty_size_by_pane_id,
            gap_cell_count,
            missing_pane_size,
            measured_pane_count,
        )?;
        let header_row_count = u16::try_from(split.children.len() - 1).ok()?;
        return Some(Size {
            column_count: shown_member_size.column_count,
            row_count: shown_member_size.row_count.checked_add(header_row_count)?,
        });
    }
    let is_horizontal_split = split.direction == SplitDirection::Horizontal;
    let mut axis_cell_count: u16 = 0;
    let mut cross_cell_count: u16 = 0;
    for (child_index, child) in split.children.iter().enumerate() {
        let child_size = measure_layout_size(
            child,
            pty_size_by_pane_id,
            gap_cell_count,
            missing_pane_size,
            measured_pane_count,
        )?;
        let (child_axis_cell_count, child_cross_cell_count) = split_axis_and_cross_cell_counts(
            child_size.column_count,
            child_size.row_count,
            is_horizontal_split,
        );
        let leading_gap_cell_count = if child_index == 0 { 0 } else { gap_cell_count };
        axis_cell_count = axis_cell_count
            .checked_add(leading_gap_cell_count)?
            .checked_add(child_axis_cell_count)?;
        cross_cell_count = child_cross_cell_count;
    }
    let (column_count, row_count) =
        split_axis_and_cross_cell_counts(axis_cell_count, cross_cell_count, is_horizontal_split);
    Some(Size {
        column_count,
        row_count,
    })
}

/// `true` when the solve of `layout_tree` over `tab_rect` with `pane_sizing`
/// shows content for exactly `measured_pane_count` panes, and each of them
/// at exactly its size in `pty_size_by_pane_id`.
fn is_every_carried_pane_size_preserved(
    layout_tree: &LayoutNode,
    tab_rect: Rect,
    pty_size_by_pane_id: &HashMap<PaneId, PtySize>,
    measured_pane_count: usize,
    pane_sizing: PaneSizing,
) -> bool {
    let layout_solve = solve_layout_with_sizing(layout_tree, tab_rect, pane_sizing);
    let mut shown_pane_count: usize = 0;
    for (pane_id, content_rect) in list_content_rects(&layout_solve) {
        let Some(content_rect) = content_rect else {
            continue;
        };
        shown_pane_count += 1;
        let carried_size = pty_size_by_pane_id.get(&pane_id).map(|pty_size| Size {
            column_count: pty_size.column_count,
            row_count: pty_size.row_count,
        });
        if carried_size != Some(content_rect.size) {
            return false;
        }
    }
    shown_pane_count == measured_pane_count
}

/// Rewrite the resize offsets in `layout_tree`, in cells. After the rewrite,
/// the solve over `tab_rect` with `pane_sizing` gives each pane the size it
/// got from the solve that applied each offset before the `preferred` targets.
///
/// Each horizontal or vertical split solves its kept children both ways. When
/// the two solves give the same sizes, the split keeps its values. When they
/// differ, each kept child's offset becomes the size the earlier solve gave
/// minus the size its share and its `preferred` target give, and a missing
/// weight is added with the default share first. A child that solves to no
/// cells keeps every value in its subtree. Every member of a stack is
/// rewritten at the size of the band the shown member holds. A pane or a
/// split with no kept child changes nothing.
///
/// 80 columns, a `preferred 20` pane beside a flexible one, offsets `+10` and
/// `-10`: the earlier solve gave 20 and 60, the share and the target give 20
/// and 60, and both offsets become `0`.
fn convert_cell_resize_offsets_at_rect(
    layout_tree: &mut LayoutNode,
    tab_rect: Rect,
    pane_sizing: PaneSizing,
) {
    let LayoutNode::Split(split) = layout_tree else {
        return;
    };
    match split.direction {
        SplitDirection::Horizontal | SplitDirection::Vertical => {
            convert_split_cell_resize_offsets(split, tab_rect, pane_sizing);
            // The child rects come from the split holding each cell count as
            // its share of the split's cells; the cell counts go back after.
            let share_weights = compute_share_weights(split, tab_rect, pane_sizing);
            let cell_weights = std::mem::replace(&mut split.weights, share_weights);
            let child_rects = compute_directional_child_rects(split, tab_rect, pane_sizing);
            split.weights = cell_weights;
            for (child, child_rect) in split.children.iter_mut().zip(child_rects) {
                if !child_rect.is_empty() {
                    convert_cell_resize_offsets_at_rect(child, child_rect, pane_sizing);
                }
            }
        }
        SplitDirection::Stacked => {
            let member_rects = compute_stacked_child_rects(split, tab_rect, pane_sizing);
            let Some(&shown_member_rect) = member_rects.get(split.get_active_child_index()) else {
                return;
            };
            if shown_member_rect.is_empty() {
                return;
            }
            for member in &mut split.children {
                convert_cell_resize_offsets_at_rect(member, shown_member_rect, pane_sizing);
            }
        }
    }
}

/// Rewrite the resize offset of each child `split` keeps inside `split_rect`,
/// as [`convert_cell_resize_offsets_at_rect`] describes for one split.
fn convert_split_cell_resize_offsets(
    split: &mut SplitNode,
    split_rect: Rect,
    pane_sizing: PaneSizing,
) {
    let kept_children = list_kept_children(split, split_rect, pane_sizing);
    let kept_weights = &kept_children.kept_weights;
    let kept_floors = &kept_children.kept_floors;
    let shared_cell_count = kept_children.shared_cell_count;

    // The earlier solve uses a copy whose weights hold each stored cell count
    // as its share of this split's cells.
    let cell_weights: Vec<SizeWeight> = kept_weights
        .iter()
        .map(|weight| SizeWeight {
            resize_offset_parts_per_million: compute_resize_offset_parts_per_million(
                i64::from(weight.resize_offset_parts_per_million),
                shared_cell_count,
            ),
            ..*weight
        })
        .collect();

    let mut earlier_cell_counts = compute_share_cell_counts(&cell_weights, shared_cell_count);
    apply_resize_offsets(&mut earlier_cell_counts, &cell_weights, shared_cell_count);
    apply_preferred_cell_counts(&mut earlier_cell_counts, &cell_weights, kept_floors);
    clamp_cell_counts_to_floors(
        &mut earlier_cell_counts,
        &cell_weights,
        kept_floors,
        shared_cell_count,
    );
    if earlier_cell_counts == distribute_axis_cells(&cell_weights, kept_floors, shared_cell_count) {
        return;
    }

    let mut target_cell_counts = compute_share_cell_counts(kept_weights, shared_cell_count);
    repair_cell_count_sum(&mut target_cell_counts, shared_cell_count);
    apply_preferred_cell_counts(&mut target_cell_counts, kept_weights, kept_floors);

    if split.weights.len() < split.children.len() {
        split
            .weights
            .resize(split.children.len(), SizeWeight::default());
    }
    let kept_child_indices = kept_children
        .is_child_kept
        .iter()
        .enumerate()
        .filter_map(|(child_index, &is_kept)| is_kept.then_some(child_index));
    for ((child_index, earlier_cell_count), target_cell_count) in kept_child_indices
        .zip(earlier_cell_counts)
        .zip(target_cell_counts)
    {
        split.weights[child_index].resize_offset_parts_per_million =
            i32::from(earlier_cell_count) - i32::from(target_cell_count);
    }
}

/// Move the resize offset of each child with a `preferred` target onto the
/// sibling that takes that child's cells, in every horizontal and vertical
/// split of `layout_tree`, stack members included. A stacked split's own
/// weights keep their values. Offsets stay in cells.
fn fold_preferred_cell_resize_offsets(layout_tree: &mut LayoutNode) {
    let LayoutNode::Split(split) = layout_tree else {
        return;
    };
    if split.direction != SplitDirection::Stacked {
        fold_split_preferred_cell_resize_offsets(split);
    }
    for child in &mut split.children {
        fold_preferred_cell_resize_offsets(child);
    }
}

/// Move the resize offset of each child of `split` with a `preferred` target,
/// in child order, onto its receiver: the trailing-most flexible sibling, the
/// child that gains a surplus above the target and gives a deficit below it
/// first. The child's own offset becomes `0`. A child with no flexible
/// sibling keeps its offset. A missing weight is added with the default share
/// before an offset is written to it. Offsets stay in cells.
///
/// `Preferred(20)`, `Flex(1)` with offsets `+10` and `-10` → `0` and `0`.
/// `Flex(1)`, `Preferred(20)`, `Flex(1)` with `+5`, `+3` and `-8` → `+5`, `0`
/// and `-5`.
fn fold_split_preferred_cell_resize_offsets(split: &mut SplitNode) {
    for child_index in 0..split.children.len() {
        let Some(child_weight) = split.weights.get(child_index) else {
            continue;
        };
        if get_preferred_cell_count(child_weight).is_none() {
            continue;
        }
        let receiver_child_index = (0..split.children.len()).rev().find(|&sibling_index| {
            let sibling_weight = split
                .weights
                .get(sibling_index)
                .copied()
                .unwrap_or_default();
            sibling_index != child_index && is_flexible(&sibling_weight)
        });
        let Some(receiver_child_index) = receiver_child_index else {
            continue;
        };
        if split.weights.len() <= receiver_child_index {
            split
                .weights
                .resize(split.children.len(), SizeWeight::default());
        }
        let folded_resize_offset =
            std::mem::take(&mut split.weights[child_index].resize_offset_parts_per_million);
        let receiver_weight = &mut split.weights[receiver_child_index];
        receiver_weight.resize_offset_parts_per_million = receiver_weight
            .resize_offset_parts_per_million
            .saturating_add(folded_resize_offset);
    }
}

#[cfg(test)]
mod tests;
