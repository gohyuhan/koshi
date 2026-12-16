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
            .settled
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
