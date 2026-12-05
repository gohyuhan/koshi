//! Tests for layout tree structure and navigation.

use std::cell::RefCell;

use koshi_core::geometry::{Direction, SplitDirection};
use koshi_core::ids::PaneId;
use serde_json::json;

use super::*;

/// Wraps a pane id in a leaf node.
fn build_pane_leaf_node(pane_id: PaneId) -> LayoutNode {
    LayoutNode::Pane(pane_id)
}

/// One pane beside a vertical pair:
///
/// ```text
/// ┌─────┬─────┐
/// │  a  │  b  │
/// │     ├─────┤
/// │     │  c  │
/// └─────┴─────┘
/// ```
fn build_nested_layout_tree(
    left_pane_id: PaneId,
    upper_right_pane_id: PaneId,
    lower_right_pane_id: PaneId,
) -> LayoutNode {
    let right_subtree = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Vertical,
        vec![
            build_pane_leaf_node(upper_right_pane_id),
            build_pane_leaf_node(lower_right_pane_id),
        ],
    ));
    LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![build_pane_leaf_node(left_pane_id), right_subtree],
    ))
}

/// A stack of `a` and `b` inside the second child of a horizontal split:
/// `horizontal(outside, stack(a, b))`, with `a` expanded.
fn build_stack_beside_pane(
    outside_pane_id: PaneId,
    first_stack_pane_id: PaneId,
    second_stack_pane_id: PaneId,
) -> LayoutNode {
    let stack_node = LayoutNode::Split(SplitNode::from_stacked_pane_ids(
        vec![first_stack_pane_id, second_stack_pane_id],
        0,
    ));
    LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![build_pane_leaf_node(outside_pane_id), stack_node],
    ))
}

/// A stack whose expanded second member is itself a stack:
/// `stack(a collapsed, stack(b expanded, c))`.
fn build_nested_stack_layout(
    first_pane_id: PaneId,
    nested_first_pane_id: PaneId,
    nested_second_pane_id: PaneId,
) -> SplitNode {
    SplitNode {
        direction: SplitDirection::Stacked,
        children: vec![
            LayoutNode::Pane(first_pane_id),
            LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                vec![nested_first_pane_id, nested_second_pane_id],
                0,
            )),
        ],
        weights: vec![SizeWeight::default(); 2],
        active_child_index: 1,
    }
}

/// The pane id whose UUID is `uuid_text`.
fn build_fixed_pane_id(uuid_text: &str) -> PaneId {
    serde_json::from_value(json!(uuid_text)).expect("a valid UUID")
}

#[test]
fn compute_split_direction_maps_each_cardinal_direction_to_its_axis() {
    assert_eq!(
        compute_split_direction(Direction::Left),
        SplitDirection::Horizontal
    );
    assert_eq!(
        compute_split_direction(Direction::Right),
        SplitDirection::Horizontal
    );
    assert_eq!(
        compute_split_direction(Direction::Up),
        SplitDirection::Vertical
    );
    assert_eq!(
        compute_split_direction(Direction::Down),
        SplitDirection::Vertical
    );
}

#[test]
fn three_child_split_preserves_pane_order() {
    let pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let layout_tree = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        pane_ids
            .iter()
            .map(|&pane_id| build_pane_leaf_node(pane_id))
            .collect(),
    ));
    assert_eq!(layout_tree.list_leaf_pane_ids(), pane_ids);
}

#[test]
fn nested_layout_tree_lists_leaves_depth_first() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    assert_eq!(
        layout_tree.list_leaf_pane_ids(),
        [left_pane_id, upper_right_pane_id, lower_right_pane_id]
    );
    assert!(layout_tree.has_pane(upper_right_pane_id));
    assert!(!layout_tree.has_pane(PaneId::new()));
}

#[test]
fn has_pane_matching_visits_leaves_depth_first_and_stops_at_the_first_match() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    let visited_pane_ids = RefCell::new(Vec::new());
    let is_upper_right_pane = |pane_id: PaneId| {
        visited_pane_ids.borrow_mut().push(pane_id);
        pane_id == upper_right_pane_id
    };
    assert!(layout_tree.has_pane_matching(&is_upper_right_pane));
    assert_eq!(
        visited_pane_ids.into_inner(),
        [left_pane_id, upper_right_pane_id]
    );
}

#[test]
fn has_pane_matching_is_false_when_no_leaf_matches_and_for_an_empty_split() {
    let layout_tree = build_nested_layout_tree(PaneId::new(), PaneId::new(), PaneId::new());
    assert!(!layout_tree.has_pane_matching(&|_| false));
    let empty_split_node = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        Vec::new(),
    ));
    assert!(!empty_split_node.has_pane_matching(&|_| true));
}

#[test]
fn a_bare_pane_is_its_own_only_leaf() {
    let pane_id = PaneId::new();
    let layout_tree = LayoutNode::Pane(pane_id);
    assert_eq!(layout_tree.list_leaf_pane_ids(), [pane_id]);
    assert!(layout_tree.has_pane(pane_id));
    assert!(!layout_tree.has_pane(PaneId::new()));
}

#[test]
fn an_empty_split_has_no_leaves() {
    let empty_split_node = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        Vec::new(),
    ));
    assert_eq!(empty_split_node.list_leaf_pane_ids(), []);
    assert!(!empty_split_node.has_pane(PaneId::new()));
}

#[test]
fn a_tree_with_no_stack_collapses_no_pane_and_shows_itself() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);

    for pane_id in [left_pane_id, upper_right_pane_id, lower_right_pane_id] {
        assert!(!layout_tree.is_pane_collapsed(pane_id, &[]));
    }
    assert_eq!(
        layout_tree.build_shown_layout_tree(&[lower_right_pane_id]),
        None
    );
    assert!(!LayoutNode::Pane(left_pane_id).is_pane_collapsed(left_pane_id, &[]));
    assert_eq!(
        LayoutNode::Pane(left_pane_id).build_shown_layout_tree(&[left_pane_id]),
        None
    );
}

#[test]
fn a_pane_the_tree_does_not_hold_is_not_collapsed() {
    let (outside_pane_id, first_stack_pane_id, second_stack_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id);

    assert!(!layout_tree.is_pane_collapsed(PaneId::new(), &[]));
}

#[test]
fn a_stack_shows_its_active_member_when_the_history_holds_none_of_its_panes() {
    let (outside_pane_id, first_stack_pane_id, second_stack_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id);

    for focus_history in [&[][..], &[outside_pane_id][..]] {
        assert!(!layout_tree.is_pane_collapsed(outside_pane_id, focus_history));
        assert!(!layout_tree.is_pane_collapsed(first_stack_pane_id, focus_history));
        assert!(layout_tree.is_pane_collapsed(second_stack_pane_id, focus_history));
        assert_eq!(layout_tree.build_shown_layout_tree(focus_history), None);
    }
}

#[test]
fn a_stack_shows_the_member_holding_the_newest_history_pane_it_holds() {
    let (outside_pane_id, first_stack_pane_id, second_stack_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id);
    let focus_history = [outside_pane_id, second_stack_pane_id, first_stack_pane_id];

    assert!(layout_tree.is_pane_collapsed(first_stack_pane_id, &focus_history));
    assert!(!layout_tree.is_pane_collapsed(second_stack_pane_id, &focus_history));
    assert_eq!(
        layout_tree.build_shown_layout_tree(&focus_history),
        Some(LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                build_pane_leaf_node(outside_pane_id),
                LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                    vec![first_stack_pane_id, second_stack_pane_id],
                    1,
                )),
            ],
        )))
    );
    assert_eq!(
        layout_tree,
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id),
        "the tree itself keeps its active member"
    );
}

#[test]
fn nested_stacks_each_show_the_member_the_same_history_picks() {
    // `stack(a, stack(b active, c) active)`.
    let (first_pane_id, nested_first_pane_id, nested_second_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree = LayoutNode::Split(build_nested_stack_layout(
        first_pane_id,
        nested_first_pane_id,
        nested_second_pane_id,
    ));

    // No history pane in either stack: each shows its active member.
    assert!(layout_tree.is_pane_collapsed(first_pane_id, &[]));
    assert!(!layout_tree.is_pane_collapsed(nested_first_pane_id, &[]));
    assert!(layout_tree.is_pane_collapsed(nested_second_pane_id, &[]));
    assert_eq!(layout_tree.build_shown_layout_tree(&[]), None);

    // `c` shows the outer member that holds it, and `c` inside it.
    let focus_history = [nested_second_pane_id];
    assert!(layout_tree.is_pane_collapsed(first_pane_id, &focus_history));
    assert!(layout_tree.is_pane_collapsed(nested_first_pane_id, &focus_history));
    assert!(!layout_tree.is_pane_collapsed(nested_second_pane_id, &focus_history));

    // `a` before `c`: the outer stack shows `a`, which collapses every leaf
    // of the inner stack. The inner stack still shows `c` inside it.
    let focus_history = [first_pane_id, nested_second_pane_id];
    assert!(!layout_tree.is_pane_collapsed(first_pane_id, &focus_history));
    assert!(layout_tree.is_pane_collapsed(nested_first_pane_id, &focus_history));
    assert!(layout_tree.is_pane_collapsed(nested_second_pane_id, &focus_history));
    assert_eq!(
        layout_tree.build_shown_layout_tree(&focus_history),
        Some(LayoutNode::Split(SplitNode {
            direction: SplitDirection::Stacked,
            children: vec![
                LayoutNode::Pane(first_pane_id),
                LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                    vec![nested_first_pane_id, nested_second_pane_id],
                    1,
                )),
            ],
            weights: vec![SizeWeight::default(); 2],
            active_child_index: 0,
        }))
    );
}

#[test]
fn get_shown_child_index_finds_the_member_holding_the_newest_history_pane() {
    // `stack(a, b active)`, and `stack(a, horizontal(b, c))`.
    let (first_pane_id, second_pane_id, third_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let stack_node = SplitNode::from_stacked_pane_ids(vec![first_pane_id, second_pane_id], 1);
    assert_eq!(
        stack_node.get_shown_child_index(&[first_pane_id, second_pane_id]),
        0
    );
    assert_eq!(
        stack_node.get_shown_child_index(&[third_pane_id, second_pane_id, first_pane_id]),
        1
    );
    assert_eq!(stack_node.get_shown_child_index(&[]), 1);

    let stack_with_split_member_node = SplitNode {
        direction: SplitDirection::Stacked,
        children: vec![
            LayoutNode::Pane(first_pane_id),
            LayoutNode::Split(SplitNode::with_equal_weights(
                SplitDirection::Horizontal,
                vec![
                    LayoutNode::Pane(second_pane_id),
                    LayoutNode::Pane(third_pane_id),
                ],
            )),
        ],
        weights: vec![SizeWeight::default(); 2],
        active_child_index: 0,
    };
    assert_eq!(
        stack_with_split_member_node.get_shown_child_index(&[third_pane_id]),
        1
    );
}

#[test]
fn a_stack_with_a_member_holding_no_pane_shows_it_only_as_its_active_member() {
    // `stack(a, horizontal(), c)` with the empty middle member active.
    let (first_pane_id, last_pane_id) = (PaneId::new(), PaneId::new());
    let stack_node = SplitNode {
        direction: SplitDirection::Stacked,
        children: vec![
            LayoutNode::Pane(first_pane_id),
            LayoutNode::Split(SplitNode::with_equal_weights(
                SplitDirection::Horizontal,
                Vec::new(),
            )),
            LayoutNode::Pane(last_pane_id),
        ],
        weights: vec![SizeWeight::default(); 3],
        active_child_index: 1,
    };
    let layout_tree = LayoutNode::Split(stack_node.clone());

    assert_eq!(stack_node.get_shown_child_index(&[]), 1);
    assert!(layout_tree.is_pane_collapsed(first_pane_id, &[]));
    assert!(layout_tree.is_pane_collapsed(last_pane_id, &[]));
    assert_eq!(stack_node.get_shown_child_index(&[last_pane_id]), 2);
    assert!(!layout_tree.is_pane_collapsed(last_pane_id, &[last_pane_id]));
}

#[test]
fn a_stack_with_an_active_index_past_its_end_shows_its_last_member() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let stack_node = SplitNode {
        direction: SplitDirection::Stacked,
        children: vec![
            LayoutNode::Pane(first_pane_id),
            LayoutNode::Pane(second_pane_id),
        ],
        weights: vec![SizeWeight::default(); 2],
        active_child_index: 5,
    };
    let layout_tree = LayoutNode::Split(stack_node.clone());

    assert!(layout_tree.is_pane_collapsed(first_pane_id, &[]));
    assert!(!layout_tree.is_pane_collapsed(second_pane_id, &[]));
    assert_eq!(layout_tree.build_shown_layout_tree(&[second_pane_id]), None);
    assert_eq!(
        layout_tree.build_shown_layout_tree(&[first_pane_id]),
        Some(LayoutNode::Split(SplitNode {
            active_child_index: 0,
            ..stack_node
        }))
    );
}

#[test]
fn path_to_a_bare_pane_is_empty() {
    let pane_id = PaneId::new();
    assert_eq!(
        LayoutNode::Pane(pane_id).find_pane_path(pane_id),
        Some(Vec::new())
    );
}

#[test]
fn find_pane_path_lists_each_child_index_taken_at_each_layout_split() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    assert_eq!(layout_tree.find_pane_path(left_pane_id), Some(vec![0]));
    assert_eq!(
        layout_tree.find_pane_path(upper_right_pane_id),
        Some(vec![1, 0])
    );
    assert_eq!(
        layout_tree.find_pane_path(lower_right_pane_id),
        Some(vec![1, 1])
    );
}

#[test]
fn find_pane_path_returns_none_for_a_missing_pane() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    assert_eq!(
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id)
            .find_pane_path(PaneId::new()),
        None
    );
    assert_eq!(
        LayoutNode::Pane(left_pane_id).find_pane_path(upper_right_pane_id),
        None
    );
}

#[test]
fn get_node_at_path_walks_from_the_root_to_the_leaf() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    assert_eq!(layout_tree.get_node_at_path(&[]), &layout_tree);
    assert_eq!(
        layout_tree.get_node_at_path(&[0]),
        &LayoutNode::Pane(left_pane_id)
    );
    assert_eq!(
        layout_tree.get_node_at_path(&[1, 0]),
        &LayoutNode::Pane(upper_right_pane_id)
    );
    assert_eq!(
        layout_tree.get_node_at_path(&[1, 1]),
        &LayoutNode::Pane(lower_right_pane_id)
    );
}

#[test]
fn get_node_at_path_mut_replaces_the_leaf_at_the_path() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id, replacement_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    *layout_tree.get_node_at_path_mut(&[1, 1]) = LayoutNode::Pane(replacement_pane_id);
    assert_eq!(
        layout_tree.list_leaf_pane_ids(),
        [left_pane_id, upper_right_pane_id, replacement_pane_id]
    );
}

#[test]
#[should_panic(expected = "path was built over this tree")]
fn get_node_at_path_panics_when_the_path_steps_into_a_pane() {
    let layout_pane_node = LayoutNode::Pane(PaneId::new());
    let _ = layout_pane_node.get_node_at_path(&[0]);
}

#[test]
fn get_split_at_path_returns_the_split_at_a_path_prefix() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    let expected_inner_split_node = SplitNode::with_equal_weights(
        SplitDirection::Vertical,
        vec![
            build_pane_leaf_node(upper_right_pane_id),
            build_pane_leaf_node(lower_right_pane_id),
        ],
    );
    assert_eq!(
        layout_tree.get_split_at_path(&[1]),
        &expected_inner_split_node
    );

    layout_tree.get_split_at_path_mut(&[1]).direction = SplitDirection::Horizontal;
    assert_eq!(
        layout_tree.get_split_at_path(&[1]).direction,
        SplitDirection::Horizontal
    );
}

#[test]
#[should_panic(expected = "path was built over this tree")]
fn get_split_at_path_panics_when_the_path_ends_on_a_pane() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    let _ = layout_tree.get_split_at_path(&[0]);
}

#[test]
fn find_containing_stack_mut_returns_none_for_a_bare_pane() {
    let pane_id = PaneId::new();
    assert_eq!(
        LayoutNode::Pane(pane_id).find_containing_stack_mut(pane_id),
        None
    );
}

#[test]
fn find_containing_stack_mut_returns_none_for_directional_splits() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree =
        build_nested_layout_tree(left_pane_id, upper_right_pane_id, lower_right_pane_id);
    assert_eq!(
        layout_tree.find_containing_stack_mut(lower_right_pane_id),
        None
    );
}

#[test]
fn find_containing_stack_mut_returns_none_for_a_missing_pane() {
    let (outside_pane_id, first_stack_pane_id, second_stack_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree =
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id);
    assert_eq!(layout_tree.find_containing_stack_mut(PaneId::new()), None);
}

#[test]
fn find_containing_stack_mut_finds_a_stack_under_a_directional_split() {
    let (outside_pane_id, first_stack_pane_id, second_stack_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree =
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id);
    let mut expected_stack_node =
        SplitNode::from_stacked_pane_ids(vec![first_stack_pane_id, second_stack_pane_id], 0);
    assert_eq!(
        layout_tree.find_containing_stack_mut(second_stack_pane_id),
        Some(&mut expected_stack_node)
    );
    assert_eq!(layout_tree.find_containing_stack_mut(outside_pane_id), None);
}

#[test]
fn find_containing_stack_mut_picks_the_innermost_nested_stack() {
    let (outer_pane_id, inner_first_pane_id, inner_second_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let outer_stack =
        build_nested_stack_layout(outer_pane_id, inner_first_pane_id, inner_second_pane_id);
    let mut layout_tree = LayoutNode::Split(outer_stack.clone());

    let mut expected_inner_stack_node =
        SplitNode::from_stacked_pane_ids(vec![inner_first_pane_id, inner_second_pane_id], 0);
    assert_eq!(
        layout_tree.find_containing_stack_mut(inner_second_pane_id),
        Some(&mut expected_inner_stack_node)
    );

    let mut expected_outer_stack_node = outer_stack;
    assert_eq!(
        layout_tree.find_containing_stack_mut(outer_pane_id),
        Some(&mut expected_outer_stack_node)
    );
}

#[test]
fn find_containing_stack_mut_edits_the_tree_in_place() {
    let (outside_pane_id, first_stack_pane_id, second_stack_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree =
        build_stack_beside_pane(outside_pane_id, first_stack_pane_id, second_stack_pane_id);
    let stack_node = layout_tree
        .find_containing_stack_mut(first_stack_pane_id)
        .expect("the pane lives in a stack");
    stack_node.active_child_index = 1;
    assert_eq!(layout_tree.get_split_at_path(&[1]).active_child_index, 1);
}

#[test]
fn stack_expands_exactly_the_active_child() {
    let pane_ids = vec![PaneId::new(), PaneId::new(), PaneId::new()];
    let stack_node = SplitNode::from_stacked_pane_ids(pane_ids.clone(), 1);

    assert_eq!(stack_node.direction, SplitDirection::Stacked);
    assert_eq!(stack_node.active_child_index, 1);
    let collapsed_child_flags: Vec<bool> = (0..stack_node.children.len())
        .map(|child_index| stack_node.is_child_collapsed(child_index))
        .collect();
    assert_eq!(collapsed_child_flags, [true, false, true]);
    assert_eq!(stack_node.weights, [SizeWeight::default(); 3]);
}

#[test]
fn stack_with_one_child_is_representable() {
    let pane_id = PaneId::new();
    let stack_node = SplitNode::from_stacked_pane_ids(vec![pane_id], 0);
    assert_eq!(
        stack_node,
        SplitNode {
            direction: SplitDirection::Stacked,
            children: vec![build_pane_leaf_node(pane_id)],
            weights: vec![SizeWeight::default()],
            active_child_index: 0,
        }
    );
    assert_eq!(
        LayoutNode::Split(stack_node).list_leaf_pane_ids(),
        [pane_id]
    );
}

#[test]
fn an_empty_stack_has_active_child_index_zero() {
    let empty_stack = SplitNode {
        direction: SplitDirection::Stacked,
        children: Vec::new(),
        weights: Vec::new(),
        active_child_index: 0,
    };
    assert_eq!(SplitNode::from_stacked_pane_ids(Vec::new(), 0), empty_stack);
    assert_eq!(SplitNode::from_stacked_pane_ids(Vec::new(), 5), empty_stack);
}

#[test]
fn stack_constructor_clamps_active_child_index_to_last_child() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let stack_node = SplitNode::from_stacked_pane_ids(vec![first_pane_id, second_pane_id], 9);
    assert_eq!(stack_node.active_child_index, 1);
    assert_eq!(
        stack_node,
        SplitNode::from_stacked_pane_ids(vec![first_pane_id, second_pane_id], 1)
    );
}

#[test]
fn an_empty_equal_weight_split_has_no_child_weights() {
    let split_node = SplitNode::with_equal_weights(SplitDirection::Vertical, Vec::new());
    assert_eq!(
        split_node,
        SplitNode {
            direction: SplitDirection::Vertical,
            children: Vec::new(),
            weights: Vec::new(),
            active_child_index: 0,
        }
    );
}

#[test]
fn an_equal_weight_stack_expands_the_first_child() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let split_node = SplitNode::with_equal_weights(
        SplitDirection::Stacked,
        vec![
            build_pane_leaf_node(first_pane_id),
            build_pane_leaf_node(second_pane_id),
        ],
    );
    let collapsed_children: Vec<bool> = (0..split_node.children.len())
        .map(|child_index| split_node.is_child_collapsed(child_index))
        .collect();
    assert_eq!(collapsed_children, [false, true]);
    assert_eq!(split_node.weights, [SizeWeight::default(); 2]);
    assert_eq!(split_node.active_child_index, 0);
}

#[test]
fn a_directional_split_collapses_no_child() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let split_node = SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            build_pane_leaf_node(first_pane_id),
            build_pane_leaf_node(second_pane_id),
        ],
    );
    assert!(!split_node.is_child_collapsed(0));
    assert!(!split_node.is_child_collapsed(1));
}

#[test]
fn an_out_of_range_active_child_index_expands_the_last_child() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let mut stack_node = SplitNode::from_stacked_pane_ids(vec![first_pane_id, second_pane_id], 0);
    stack_node.active_child_index = 9;
    assert!(stack_node.is_child_collapsed(0));
    assert!(!stack_node.is_child_collapsed(1));
}

#[test]
fn a_child_index_past_the_last_child_is_not_collapsed() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let stack_node = SplitNode::from_stacked_pane_ids(vec![first_pane_id, second_pane_id], 0);
    assert!(!stack_node.is_child_collapsed(2));

    let empty_stack = SplitNode::from_stacked_pane_ids(Vec::new(), 0);
    assert!(!empty_stack.is_child_collapsed(0));
}

#[test]
fn active_child_index_clamps_to_last_child_and_empty_split_uses_zero() {
    let mut stack_node = SplitNode::from_stacked_pane_ids(vec![PaneId::new(), PaneId::new()], 0);
    assert_eq!(stack_node.get_active_child_index(), 0);
    stack_node.active_child_index = 1;
    assert_eq!(stack_node.get_active_child_index(), 1);
    stack_node.active_child_index = 2;
    assert_eq!(stack_node.get_active_child_index(), 1);
    stack_node.active_child_index = usize::MAX;
    assert_eq!(stack_node.get_active_child_index(), 1);

    let empty_stack = SplitNode::from_stacked_pane_ids(Vec::new(), 0);
    assert_eq!(empty_stack.get_active_child_index(), 0);
}

#[test]
fn mixed_layout_tree_with_a_stack_round_trips_through_serde() {
    let (left_pane_id, upper_right_pane_id, lower_right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    // Nested splits with a stack on one side, exercising every node kind.
    let stack_node = LayoutNode::Split(SplitNode::from_stacked_pane_ids(
        vec![upper_right_pane_id, lower_right_pane_id],
        0,
    ));
    let layout_tree = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![build_pane_leaf_node(left_pane_id), stack_node],
    ));

    let serialized_tree_json = serde_json::to_string(&layout_tree).expect("serialize");
    let deserialized_tree: LayoutNode =
        serde_json::from_str(&serialized_tree_json).expect("deserialize");
    assert_eq!(layout_tree, deserialized_tree);
}

#[test]
fn a_pane_serializes_as_a_tagged_uuid() {
    let pane_id = build_fixed_pane_id("00000000-0000-0000-0000-000000000001");
    assert_eq!(
        serde_json::to_value(LayoutNode::Pane(pane_id)).expect("serialize"),
        json!({ "Pane": "00000000-0000-0000-0000-000000000001" })
    );
}

#[test]
fn a_stack_serializes_field_by_field() {
    let first_pane_id = build_fixed_pane_id("00000000-0000-0000-0000-000000000001");
    let second_pane_id = build_fixed_pane_id("00000000-0000-0000-0000-000000000002");
    let layout_tree = LayoutNode::Split(SplitNode::from_stacked_pane_ids(
        vec![first_pane_id, second_pane_id],
        1,
    ));
    let default_size_weight_json = json!({
        "primary_constraint": { "Flex": 1 },
        "minimum_cell_count": null,
        "preferred_cell_count": null,
        "resize_offset_parts_per_million": 0
    });
    assert_eq!(
        serde_json::to_value(&layout_tree).expect("serialize"),
        json!({
            "Split": {
                "direction": "Stacked",
                "children": [
                    { "Pane": "00000000-0000-0000-0000-000000000001" },
                    { "Pane": "00000000-0000-0000-0000-000000000002" }
                ],
                "weights": [default_size_weight_json.clone(), default_size_weight_json],
                "active_child_index": 1
            }
        })
    );
}

#[test]
fn a_deserialized_active_index_past_the_last_child_is_kept_and_clamped_on_read() {
    let default_size_weight_json = json!({
        "primary_constraint": { "Flex": 1 },
        "minimum_cell_count": null,
        "preferred_cell_count": null,
        "resize_offset_parts_per_million": 0
    });
    let split_node: SplitNode = serde_json::from_value(json!({
        "direction": "Stacked",
        "children": [
            { "Pane": "00000000-0000-0000-0000-000000000001" },
            { "Pane": "00000000-0000-0000-0000-000000000002" }
        ],
        "weights": [default_size_weight_json.clone(), default_size_weight_json],
        "active_child_index": 9
    }))
    .expect("deserialize");
    assert_eq!(split_node.active_child_index, 9);
    assert_eq!(split_node.get_active_child_index(), 1);
}

#[test]
fn a_split_child_wrapped_in_a_node_record_is_refused() {
    let default_size_weight_json = json!({
        "primary_constraint": { "Flex": 1 },
        "minimum_cell_count": null,
        "preferred_cell_count": null,
        "resize_offset_parts_per_million": 0
    });
    let split_node_deserialization_error = serde_json::from_value::<SplitNode>(json!({
        "direction": "Horizontal",
        "children": [{ "node": { "Pane": "00000000-0000-0000-0000-000000000001" } }],
        "weights": [default_size_weight_json],
        "active_child_index": 0
    }))
    .expect_err("a child is the node itself");

    assert_eq!(
        split_node_deserialization_error.to_string(),
        "unknown variant `node`, expected `Pane` or `Split`"
    );
}

#[test]
fn cloned_layout_tree_does_not_change_when_original_changes() {
    let (first_pane_id, second_pane_id, third_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut layout_tree = build_nested_layout_tree(first_pane_id, second_pane_id, third_pane_id);
    let original_layout_tree = layout_tree.clone();

    // Mutate the original: set the root split's active child and push
    // another child onto it.
    if let LayoutNode::Split(split_node) = &mut layout_tree {
        split_node.active_child_index = 1;
        split_node
            .children
            .push(build_pane_leaf_node(PaneId::new()));
        split_node.weights.push(SizeWeight::default());
    }

    assert_ne!(layout_tree, original_layout_tree);
    assert_eq!(
        original_layout_tree,
        build_nested_layout_tree(first_pane_id, second_pane_id, third_pane_id)
    );
}
