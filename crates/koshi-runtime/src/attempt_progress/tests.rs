//! Tests for reading whether an attempt moved bytes from its held byte
//! counts.

use super::*;

/// The progress of an attempt that reported `held_byte_counts`, in order.
fn record_held_byte_counts(held_byte_counts: &[u64]) -> AttemptProgress {
    let mut attempt_progress = AttemptProgress::default();
    for held_byte_count in held_byte_counts {
        attempt_progress.record_held_byte_count(*held_byte_count);
    }
    attempt_progress
}

#[test]
fn an_attempt_whose_counts_never_rise_moved_no_bytes() {
    for held_byte_counts in [&[][..], &[0], &[5], &[5, 5], &[5, 0], &[5, 3, 3]] {
        assert!(
            !record_held_byte_counts(held_byte_counts).has_moved_bytes(),
            "{held_byte_counts:?}"
        );
    }
}

#[test]
fn an_attempt_with_a_count_above_the_count_before_it_moved_bytes() {
    for held_byte_counts in [&[0, 1][..], &[5, 6], &[3, 0, 2], &[3, 4, 0]] {
        assert!(
            record_held_byte_counts(held_byte_counts).has_moved_bytes(),
            "{held_byte_counts:?}"
        );
    }
}
