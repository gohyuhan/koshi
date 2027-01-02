//! Tests for the read-ahead windows: which reads open one, how it grows, and
//! what ends it. Also how many blocks one call ahead brings.

use super::*;

const FILE_BLOCK_COUNT: u64 = 1000;

fn file_path(file_name: &str) -> Vec<String> {
    vec!["folder".to_string(), file_name.to_string()]
}

/// Read each block of `block_indexes` of one file, and answer the windows.
fn read_blocks(
    read_ahead: &mut ReadAhead,
    block_indexes: impl IntoIterator<Item = u64>,
) -> Vec<Range<u64>> {
    block_indexes
        .into_iter()
        .map(|block_index| {
            read_ahead.note_read(
                &file_path("a.bin"),
                "v1",
                block_index..block_index + 1,
                FILE_BLOCK_COUNT,
            )
        })
        .filter(|window| !window.is_empty())
        .collect()
}

#[test]
fn reads_in_order_open_a_window_that_doubles_to_its_limit() {
    let mut read_ahead = ReadAhead::default();
    assert_eq!(
        read_blocks(&mut read_ahead, 0..70),
        [
            2..6,
            6..12,
            12..24,
            24..47,
            47..86,
            86..93,
            93..100,
            100..107,
            107..114,
            114..121,
            121..128
        ]
    );
}

#[test]
fn the_answer_of_a_full_call_fits_in_the_receive_window_of_its_stream() {
    assert_eq!(MAX_CALL_BLOCK_COUNT, 7);
}

#[test]
fn a_lone_read_and_reads_at_far_places_open_no_window() {
    let mut read_ahead = ReadAhead::default();
    assert_eq!(read_blocks(&mut read_ahead, [0]), []);
    assert_eq!(read_blocks(&mut read_ahead, [500, 100, 900, 300]), []);
}

#[test]
fn reads_that_arrive_side_by_side_still_count_as_in_order() {
    let mut read_ahead = ReadAhead::default();
    assert_eq!(
        read_blocks(&mut read_ahead, [0, 2, 1, 4, 3, 6, 5]),
        [3..7, 7..13]
    );
}

#[test]
fn several_reads_of_one_block_open_no_window() {
    let mut read_ahead = ReadAhead::default();
    assert_eq!(read_blocks(&mut read_ahead, [0, 0, 0, 0]), []);
}

#[test]
fn a_window_ends_at_the_end_of_the_file() {
    let mut read_ahead = ReadAhead::default();
    let mut windows = Vec::new();
    for block_index in 0..5 {
        windows.push(read_ahead.note_read(
            &file_path("a.bin"),
            "v1",
            block_index..block_index + 1,
            5,
        ));
    }
    assert_eq!(windows, [0..0, 2..5, 5..5, 5..5, 5..5]);
}

#[test]
fn another_version_of_the_file_starts_again() {
    let mut read_ahead = ReadAhead::default();
    read_blocks(&mut read_ahead, 0..5);
    assert_eq!(
        read_ahead.note_read(&file_path("a.bin"), "v2", 5..6, FILE_BLOCK_COUNT),
        0..0
    );
    assert_eq!(
        read_ahead.note_read(&file_path("a.bin"), "v2", 6..7, FILE_BLOCK_COUNT),
        7..11
    );
}

#[test]
fn a_slow_link_makes_the_window_smaller_and_a_fast_one_larger() {
    let mut read_ahead = ReadAhead::default();
    assert_eq!(read_blocks(&mut read_ahead, 0..10), [2..6, 6..12, 12..24]);
    read_ahead.note_call(0, SLOW_CALL_DURATION + Duration::from_millis(1));
    assert_eq!(read_blocks(&mut read_ahead, 10..20), []);
    read_ahead.note_call(0, SLOW_CALL_DURATION);
    assert_eq!(read_blocks(&mut read_ahead, 20..30), [24..30, 30..42]);
}

#[test]
fn the_file_read_longest_ago_leaves_a_full_table() {
    let mut read_ahead = ReadAhead::default();
    for file_index in 0..=MAX_FOLLOWED_FILE_COUNT {
        read_ahead.note_read(&file_path(&file_index.to_string()), "v1", 0..1, 9);
    }
    assert_eq!(
        read_ahead.followed_file_by_path.len(),
        MAX_FOLLOWED_FILE_COUNT
    );
    assert!(!read_ahead
        .followed_file_by_path
        .contains_key(&file_path("0")));
    assert_eq!(read_ahead.note_read(&file_path("1"), "v1", 1..2, 9), 2..6);
}

#[test]
fn a_call_brings_the_blocks_that_the_last_call_moved_in_half_a_second() {
    let mut read_ahead = ReadAhead::default();
    assert_eq!(read_ahead.get_call_block_count(), 1);
    // (file bytes of the last call, its duration, blocks of the next call)
    let rows = [
        (RANGE_CACHE_BLOCK_BYTE_COUNT, Duration::from_secs(2), 1),
        (RANGE_CACHE_BLOCK_BYTE_COUNT, Duration::from_millis(125), 4),
        (
            4 * RANGE_CACHE_BLOCK_BYTE_COUNT,
            Duration::from_millis(250),
            7,
        ),
        (
            7 * RANGE_CACHE_BLOCK_BYTE_COUNT,
            Duration::from_millis(500),
            7,
        ),
        (
            3 * RANGE_CACHE_BLOCK_BYTE_COUNT,
            Duration::from_millis(500),
            3,
        ),
        (0, Duration::from_millis(10), 1),
        (RANGE_CACHE_BLOCK_BYTE_COUNT, Duration::ZERO, 7),
        (u64::MAX, Duration::from_micros(1), 7),
    ];
    for (answer_byte_count, call_duration, call_block_count) in rows {
        read_ahead.note_call(answer_byte_count, call_duration);
        assert_eq!(
            read_ahead.get_call_block_count(),
            call_block_count,
            "{answer_byte_count} bytes in {call_duration:?}"
        );
    }
}

#[test]
fn the_bytes_of_a_round_trip_come_from_the_rate_of_the_last_call() {
    let mut read_ahead = ReadAhead::default();
    let round_trip_duration = Duration::from_millis(100);
    assert_eq!(
        read_ahead.compute_round_trip_byte_count(round_trip_duration),
        None
    );
    read_ahead.note_call(0, Duration::from_millis(10));
    assert_eq!(
        read_ahead.compute_round_trip_byte_count(round_trip_duration),
        None
    );
    read_ahead.note_call(1024 * 1024, Duration::from_secs(1));
    assert_eq!(
        read_ahead.compute_round_trip_byte_count(round_trip_duration),
        Some(104_857)
    );
    // The rate stops at `u64::MAX` bytes per second.
    read_ahead.note_call(u64::MAX, Duration::from_micros(1));
    assert_eq!(
        read_ahead.compute_round_trip_byte_count(round_trip_duration),
        Some(u64::MAX / 10)
    );
}
