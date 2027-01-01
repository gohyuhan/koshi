//! Whether a link that a call waits on still answers.
//!
//! A waiter calls `ForwardStreamEngine::check_waiting_link`. After
//! [`CHECK_START_WAIT_DURATION`] with no byte from the peer, the engine sends a
//! `LinkProbe`, and one [`LinkCheck`] runs for every waiter. The link is silent
//! when a whole answer window passes with no byte from the peer, and the peer
//! acknowledged no byte that was written before the check started. The window is
//! [`MIN_ANSWER_WINDOW_DURATION`], or twice the measured round trip when that is
//! longer.

use std::time::{Duration, Instant};

use crate::tls::SentByteCounts;

#[cfg(test)]
mod tests;

/// How long a waiter waits with no byte from the peer before the check starts:
/// 750 ms.
pub(super) const CHECK_START_WAIT_DURATION: Duration = Duration::from_millis(750);

/// The shortest answer window: 1.5 seconds.
const MIN_ANSWER_WINDOW_DURATION: Duration = Duration::from_millis(1500);

/// The check that runs on one link.
#[derive(Debug, Clone, Copy)]
pub(super) struct LinkCheck {
    window_started_at: Instant,
    seen_read_count: u64,
    window_start_counts: SentByteCounts,
    /// The bytes written to the socket when the check started.
    written_byte_count_at_start: u64,
}

/// What one look at a running check finds.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LinkCheckVerdict {
    /// A byte from the peer arrived: the check ends.
    Answered,
    /// The window has this much time left.
    Wait(Duration),
    /// No answer, and no byte on its way out moved.
    Silent,
}

/// The answer window of a link whose round trip is `round_trip_duration`.
pub(super) fn compute_answer_window(round_trip_duration: Duration) -> Duration {
    MIN_ANSWER_WINDOW_DURATION.max(round_trip_duration.saturating_mul(2))
}

impl LinkCheck {
    /// The check that starts at `current_time`.
    pub(super) fn start(
        current_time: Instant,
        seen_read_count: u64,
        sent_byte_counts: SentByteCounts,
    ) -> LinkCheck {
        LinkCheck {
            window_started_at: current_time,
            seen_read_count,
            window_start_counts: sent_byte_counts,
            written_byte_count_at_start: sent_byte_counts.written_byte_count,
        }
    }

    /// Judge the check at `current_time`, from the reads and the sent bytes of
    /// the link. A window in which the peer acknowledged bytes that were written
    /// before the check starts a new window.
    pub(super) fn judge(
        &mut self,
        current_time: Instant,
        read_count: u64,
        sent_byte_counts: SentByteCounts,
        round_trip_duration: Duration,
    ) -> LinkCheckVerdict {
        if read_count != self.seen_read_count {
            return LinkCheckVerdict::Answered;
        }
        let answer_window = compute_answer_window(round_trip_duration);
        let elapsed = current_time.saturating_duration_since(self.window_started_at);
        if elapsed < answer_window {
            return LinkCheckVerdict::Wait(answer_window - elapsed);
        }
        let start_acknowledged = self.window_start_counts.acknowledged_byte_count;
        let is_earlier_data_moving = start_acknowledged < self.written_byte_count_at_start
            && sent_byte_counts.acknowledged_byte_count > start_acknowledged;
        if !is_earlier_data_moving {
            return LinkCheckVerdict::Silent;
        }
        self.window_started_at = current_time;
        self.window_start_counts = sent_byte_counts;
        LinkCheckVerdict::Wait(answer_window)
    }
}
