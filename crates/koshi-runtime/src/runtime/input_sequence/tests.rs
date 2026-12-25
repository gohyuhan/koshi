//! Tests for numbered input settlement and prompt sequence state.

use super::*;

fn sequence(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("test sequence is non-zero")
}

#[test]
fn input_settles_only_after_fifty_milliseconds() {
    let pane_id = PaneId::new();
    let taken_at = Instant::now();
    let mut view = InputSequenceView::default();
    view.record_input_taken(pane_id, sequence(12), taken_at);
    assert!(!view.advance_to(taken_at + Duration::from_millis(49)));
    assert_eq!(
        view.pane_by_id[&pane_id]
            .unsettled_inputs
            .front()
            .map(|input| input.input_sequence),
        Some(sequence(12))
    );
    assert!(view.advance_to(taken_at + INPUT_SEQUENCE_SETTLE_DURATION));
    assert_eq!(
        view.pane_by_id[&pane_id]
            .settled_inputs
            .back()
            .map(|input| input.input_sequence),
        Some(sequence(12))
    );
    assert!(view.pane_by_id[&pane_id].unsettled_inputs.is_empty());
}

#[test]
fn prompt_names_newest_input_taken_before_prompt_read() {
    let pane_id = PaneId::new();
    let taken_at = Instant::now();
    let mut view = InputSequenceView::default();
    view.record_input_taken(pane_id, sequence(3), taken_at);
    view.record_input_taken(pane_id, sequence(4), taken_at + Duration::from_millis(10));
    assert!(view.record_prompt_input(pane_id, taken_at + Duration::from_millis(5)));
    assert_eq!(
        view.pane_by_id[&pane_id]
            .pending_prompt
            .as_ref()
            .map(|pending| pending.input_sequence),
        Some(sequence(3))
    );
    assert!(view.record_prompt_input(pane_id, taken_at + Duration::from_millis(20)));
    assert_eq!(
        view.pane_by_id[&pane_id]
            .pending_prompt
            .as_ref()
            .map(|pending| pending.input_sequence),
        Some(sequence(4))
    );
}

#[test]
fn a_command_that_starts_before_a_frame_carries_the_prompt_drops_the_prompt() {
    let pane_id = PaneId::new();
    let other_pane_id = PaneId::new();
    let taken_at = Instant::now();
    let mut view = InputSequenceView::default();
    for (prompt_pane_id, input_sequence) in [(pane_id, 3), (other_pane_id, 4)] {
        view.record_input_taken(prompt_pane_id, sequence(input_sequence), taken_at);
        assert!(view.record_prompt_input(prompt_pane_id, taken_at));
    }

    view.clear_prompt_input(pane_id);

    let list_prompt_values = |view: &InputSequenceView| {
        [pane_id, other_pane_id].map(|prompt_pane_id| {
            view.prompt_input_sequence_for_next_frame(&view.pane_by_id[&prompt_pane_id])
        })
    };
    assert_eq!(list_prompt_values(&view), [None, Some(sequence(4))]);

    assert!(view.record_prompt_input(pane_id, taken_at));
    assert_eq!(
        list_prompt_values(&view),
        [Some(sequence(3)), Some(sequence(4))]
    );
}

#[test]
fn held_prompt_finds_settled_input_taken_before_its_read_after_retention() {
    let pane_id = PaneId::new();
    let taken_at = Instant::now();
    let mut view = InputSequenceView::default();
    view.record_input_taken(pane_id, sequence(3), taken_at);
    view.record_input_taken(pane_id, sequence(4), taken_at + Duration::from_millis(20));
    assert!(view
        .advance_to(taken_at + INPUT_SEQUENCE_PROMPT_HISTORY_DURATION + Duration::from_millis(10)));
    assert!(view.record_prompt_input(pane_id, taken_at + Duration::from_millis(10)));
    assert_eq!(
        view.pane_by_id[&pane_id]
            .pending_prompt
            .as_ref()
            .map(|pending| pending.input_sequence),
        Some(sequence(3))
    );
}

#[test]
fn replacement_frame_keeps_queued_prompt_number() {
    let pane_id = PaneId::new();
    let taken_at = Instant::now();
    let mut view = InputSequenceView::default();
    view.record_input_taken(pane_id, sequence(8), taken_at);
    assert!(view.record_prompt_input(pane_id, taken_at));
    view.record_frame_queued(
        1,
        vec![(
            pane_id,
            PaneInputSequenceValue {
                taken_input_sequence: Some(sequence(8)),
                settled_input_sequence: None,
                prompt_input_sequence: Some(sequence(8)),
            },
        )],
    );
    let pane_sequence_state = &view.pane_by_id[&pane_id];
    assert_eq!(
        view.prompt_input_sequence_for_next_frame(pane_sequence_state),
        Some(sequence(8))
    );
}

#[test]
fn prompt_history_drops_inputs_before_the_retention_window() {
    let pane_id = PaneId::new();
    let taken_at = Instant::now();
    let mut view = InputSequenceView::default();
    view.record_input_taken(pane_id, sequence(3), taken_at);
    view.record_input_taken(pane_id, sequence(4), taken_at + Duration::from_millis(10));
    assert!(view.advance_to(
        taken_at + INPUT_SEQUENCE_SETTLE_DURATION + INPUT_SEQUENCE_PROMPT_HISTORY_DURATION
    ));
    assert_eq!(
        view.pane_by_id[&pane_id]
            .settled_inputs
            .iter()
            .map(|input| input.input_sequence)
            .collect::<Vec<_>>(),
        vec![sequence(4)]
    );
}
