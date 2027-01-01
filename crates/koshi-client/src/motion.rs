//! The clock of every motion a viewer draws: the slide of the tiled panes, the
//! slides of floating panes to and from the tray, the toast and the
//! notification center.
//!
//! A motion starts at an `Instant` and runs for a duration with one ease-out
//! curve. While it runs, the client redraws once per frame interval of
//! `max-frames-per-second`. A position between two cells comes from
//! [`interpolate_coordinate`].

use std::time::{Duration, Instant};

use koshi_core::geometry::{Point, Rect, Size};

#[cfg(test)]
mod tests;

/// How long one slide of the tiled panes, a floating pane, or the notification
/// center runs: 160 ms.
pub(crate) const SLIDE_DURATION: Duration = Duration::from_millis(160);

/// The parts one whole motion divides into for [`interpolate_coordinate`].
const PROGRESS_STEP_COUNT: i64 = 1 << 16;

/// The eased progress at `current_time` of a motion that began at `started_at`
/// and runs `duration`: `0.0` at the start, `1.0` from `duration` on, and
/// `1.0` for a `duration` of zero. Halfway through, it is `0.875`.
pub(crate) fn compute_motion_progress(
    started_at: Instant,
    duration: Duration,
    current_time: Instant,
) -> f32 {
    let elapsed_duration = current_time.saturating_duration_since(started_at);
    if elapsed_duration >= duration {
        return 1.0;
    }
    let linear_progress = elapsed_duration.as_secs_f32() / duration.as_secs_f32();
    1.0 - (1.0 - linear_progress).powi(3)
}

/// How long from `current_time` until a motion that began at `started_at` and
/// runs `duration` is drawn next: `frame_interval`, or the time the motion has
/// left when that is shorter.
pub(crate) fn compute_next_motion_wakeup(
    started_at: Instant,
    duration: Duration,
    current_time: Instant,
    frame_interval: Duration,
) -> Duration {
    duration
        .saturating_sub(current_time.saturating_duration_since(started_at))
        .min(frame_interval)
}

/// The cell coordinate `progress` of the way from `from_coordinate` to
/// `to_coordinate`, rounded to the nearest cell, halves up. `progress` is
/// clamped to `0.0..=1.0`.
///
/// Two coordinates that differ by the same cell count at the start and at the
/// end differ by that count at every progress, and a coordinate that is at
/// most another at both ends is at most it at every progress.
pub(crate) fn interpolate_coordinate(
    from_coordinate: u16,
    to_coordinate: u16,
    progress: f32,
) -> u16 {
    let step = (f64::from(progress.clamp(0.0, 1.0)) * PROGRESS_STEP_COUNT as f64).round() as i64;
    let scaled_coordinate =
        i64::from(from_coordinate) * (PROGRESS_STEP_COUNT - step) + i64::from(to_coordinate) * step;
    let rounded_coordinate = (scaled_coordinate + PROGRESS_STEP_COUNT / 2) / PROGRESS_STEP_COUNT;
    // Between two `u16` values, so it fits one.
    rounded_coordinate as u16
}

/// The box `progress` of the way from `from_rect` to `to_rect`. Each of its
/// four edges moves on its own ([`interpolate_coordinate`]).
pub(crate) fn interpolate_rect(from_rect: Rect, to_rect: Rect, progress: f32) -> Rect {
    let interpolate_edge =
        |from_edge: u16, to_edge: u16| interpolate_coordinate(from_edge, to_edge, progress);
    let get_end_column = |rect: Rect| rect.origin.column.saturating_add(rect.size.column_count);
    let get_end_row = |rect: Rect| rect.origin.row.saturating_add(rect.size.row_count);
    let origin = Point {
        column: interpolate_edge(from_rect.origin.column, to_rect.origin.column),
        row: interpolate_edge(from_rect.origin.row, to_rect.origin.row),
    };
    Rect::from_origin_and_size(
        origin,
        Size {
            column_count: interpolate_edge(get_end_column(from_rect), get_end_column(to_rect))
                .saturating_sub(origin.column),
            row_count: interpolate_edge(get_end_row(from_rect), get_end_row(to_rect))
                .saturating_sub(origin.row),
        },
    )
}
