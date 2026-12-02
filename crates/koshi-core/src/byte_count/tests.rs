//! Tests for the byte counts written for a person to read.

use super::*;

#[test]
fn format_byte_count_writes_bytes_below_one_kilobyte_as_a_whole_number() {
    assert_eq!(format_byte_count(0), "0 B");
    assert_eq!(format_byte_count(999), "999 B");
}

#[test]
fn format_byte_count_writes_one_decimal_place_below_one_hundred_of_the_unit() {
    assert_eq!(format_byte_count(1000), "1.0 kB");
    assert_eq!(format_byte_count(1_500), "1.5 kB");
    assert_eq!(format_byte_count(2_400_000), "2.4 MB");
    assert_eq!(format_byte_count(12_149_999), "12.1 MB");
    assert_eq!(format_byte_count(12_150_000), "12.2 MB");
}

#[test]
fn format_byte_count_writes_a_whole_number_from_one_hundred_of_the_unit() {
    assert_eq!(format_byte_count(99_950), "100 kB");
    assert_eq!(format_byte_count(312_000_000), "312 MB");
    assert_eq!(format_byte_count(999_499), "999 kB");
}

#[test]
fn format_byte_count_moves_to_the_next_unit_when_rounding_reaches_one_thousand() {
    assert_eq!(format_byte_count(999_500), "1.0 MB");
    assert_eq!(format_byte_count(999_950), "1.0 MB");
    assert_eq!(format_byte_count(1_400_000_000), "1.4 GB");
}

#[test]
fn format_byte_count_writes_the_largest_count_in_exabytes() {
    assert_eq!(format_byte_count(999_500_000_000_000_000), "1.0 EB");
    assert_eq!(format_byte_count(u64::MAX), "18.4 EB");
}
