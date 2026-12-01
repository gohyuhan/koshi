//! Tests for the UTC calendar text: the RFC 3339 form on every boundary a
//! calendar has, the basic stamp, and the stamp read back to its moment.

use std::time::{Duration, SystemTime};

use super::*;

/// The moment `unix_seconds` whole seconds after the Unix epoch.
fn build_time_after_epoch(unix_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(unix_seconds)
}

#[test]
fn a_utc_timestamp_of_the_epoch_is_its_first_second() {
    assert_eq!(
        format_utc_timestamp(SystemTime::UNIX_EPOCH),
        "1970-01-01T00:00:00Z"
    );
}

#[test]
fn a_utc_timestamp_names_the_date_and_the_time_of_day() {
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(1_735_689_600)),
        "2025-01-01T00:00:00Z"
    );
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(1234)),
        "1970-01-01T00:20:34Z"
    );
}

#[test]
fn a_utc_timestamp_prints_a_leap_day_and_the_day_after_a_century_leap_day() {
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(1_709_210_096)),
        "2024-02-29T12:34:56Z"
    );
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(951_868_800)),
        "2000-03-01T00:00:00Z"
    );
}

#[test]
fn a_utc_timestamp_skips_february_29_in_a_century_year_not_divisible_by_400() {
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(951_782_400)),
        "2000-02-29T00:00:00Z"
    );
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(4_107_542_399)),
        "2100-02-28T23:59:59Z"
    );
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(4_107_542_400)),
        "2100-03-01T00:00:00Z"
    );
}

#[test]
fn a_utc_timestamp_drops_the_part_of_a_second() {
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(1_735_689_600) + Duration::from_millis(999)),
        "2025-01-01T00:00:00Z"
    );
}

#[test]
fn a_utc_timestamp_keeps_four_year_digits_through_9999_and_widens_after() {
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(253_402_300_799)),
        "9999-12-31T23:59:59Z"
    );
    assert_eq!(
        format_utc_timestamp(build_time_after_epoch(253_402_300_800)),
        "+10000-01-01T00:00:00Z"
    );
}

#[test]
fn a_utc_timestamp_before_the_epoch_floors_to_the_earlier_second() {
    assert_eq!(
        format_utc_timestamp(SystemTime::UNIX_EPOCH - Duration::from_secs(1)),
        "1969-12-31T23:59:59Z"
    );
    assert_eq!(
        format_utc_timestamp(SystemTime::UNIX_EPOCH - Duration::from_millis(500)),
        "1969-12-31T23:59:59Z"
    );
}

#[cfg(unix)]
#[test]
fn a_utc_timestamp_prints_year_zero_with_four_digits_and_year_minus_one_widened() {
    assert_eq!(
        format_utc_timestamp(SystemTime::UNIX_EPOCH - Duration::from_secs(62_167_219_200)),
        "0000-01-01T00:00:00Z"
    );
    assert_eq!(
        format_utc_timestamp(SystemTime::UNIX_EPOCH - Duration::from_secs(62_167_219_201)),
        "-00001-12-31T23:59:59Z"
    );
}

#[cfg(unix)]
#[test]
fn a_utc_timestamp_prints_the_latest_moment_a_unix_clock_holds() {
    let latest_unix_time =
        SystemTime::UNIX_EPOCH + Duration::new(9_223_372_036_854_775_807, 999_999_999);
    assert_eq!(
        format_utc_timestamp(latest_unix_time),
        "+292277026596-12-04T15:30:07Z"
    );
}

#[cfg(unix)]
#[test]
fn a_utc_timestamp_prints_the_earliest_moment_a_unix_clock_holds() {
    let earliest_unix_time =
        SystemTime::UNIX_EPOCH - Duration::from_secs(9_223_372_036_854_775_808);
    assert_eq!(
        format_utc_timestamp(earliest_unix_time),
        "-292277022657-01-27T08:29:52Z"
    );
}

#[cfg(windows)]
#[test]
fn a_utc_timestamp_prints_the_latest_moment_a_windows_clock_holds() {
    let latest_windows_time = SystemTime::UNIX_EPOCH + Duration::new(910_692_730_085, 477_580_700);
    assert_eq!(
        format_utc_timestamp(latest_windows_time),
        "+30828-09-14T02:48:05Z"
    );
}

#[test]
fn a_basic_stamp_holds_no_separator_but_the_t() {
    assert_eq!(
        format_utc_basic_stamp(build_time_after_epoch(1_795_773_600)),
        "20261127T100000Z"
    );
    assert_eq!(
        format_utc_basic_stamp(build_time_after_epoch(1_709_210_096) + Duration::from_millis(900)),
        "20240229T123456Z"
    );
}

#[test]
fn a_basic_stamp_reads_back_to_the_second_it_names() {
    for unix_seconds in [
        0,
        1234,
        951_782_400,
        1_709_210_096,
        4_107_542_399,
        253_402_300_799,
    ] {
        let timestamp = build_time_after_epoch(unix_seconds);

        assert_eq!(
            parse_utc_basic_stamp(&format_utc_basic_stamp(timestamp)),
            Some(timestamp),
            "{unix_seconds}"
        );
    }
    assert_eq!(
        parse_utc_basic_stamp("19691231T235959Z"),
        Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1))
    );
}

#[test]
fn a_basic_stamp_that_names_no_moment_reads_as_none() {
    for refused_stamp in [
        "",
        "20261127T100000",
        "20261127T100000Z1",
        "20261127 100000Z",
        "2026112xT100000Z",
        "+0261127T100000Z",
        "20261327T100000Z",
        "20260027T100000Z",
        "20260230T100000Z",
        "21000229T000000Z",
        "20261127T240000Z",
        "20261127T106000Z",
        "20261127T100060Z",
        "staging-a1b2c3d",
    ] {
        assert_eq!(
            parse_utc_basic_stamp(refused_stamp),
            None,
            "{refused_stamp:?}"
        );
    }
    assert_eq!(
        parse_utc_basic_stamp("20000229T000000Z"),
        Some(build_time_after_epoch(951_782_400))
    );
}
