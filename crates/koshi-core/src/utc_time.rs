//! UTC calendar text for a moment: the RFC 3339 form every report prints,
//! and the basic ISO 8601 stamp that names a folder or a file.
//!
//! Dates follow the proleptic Gregorian calendar with year `0` before year
//! `1`.

use std::time::{Duration, SystemTime};

/// Seconds in one day.
const SECONDS_PER_DAY: i128 = 86_400;

/// One moment's calendar fields in UTC, floored to the whole second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UtcDateTime {
    /// The year: `0` is the year before `1`, and may be negative.
    year: i128,
    /// The month, `1` to `12`.
    month: i128,
    /// The day of the month, `1` to `31`.
    day_of_month: i128,
    /// The seconds since midnight, `0` to `86399`.
    second_of_day: i128,
}

impl UtcDateTime {
    /// The calendar fields of `timestamp`. A moment between two whole
    /// seconds floors to the earlier one, before the epoch too.
    fn from_system_time(timestamp: SystemTime) -> UtcDateTime {
        let unix_seconds: i128 = match timestamp.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration_after_epoch) => i128::from(duration_after_epoch.as_secs()),
            Err(before_epoch_error) => {
                let duration_before_epoch = before_epoch_error.duration();
                let whole_seconds_before_epoch = i128::from(duration_before_epoch.as_secs());
                if duration_before_epoch.subsec_nanos() == 0 {
                    -whole_seconds_before_epoch
                } else {
                    -whole_seconds_before_epoch - 1
                }
            }
        };
        let second_of_day = unix_seconds.rem_euclid(SECONDS_PER_DAY);

        // Howard Hinnant's `civil_from_days`: the day count is shifted to start
        // on 0000-03-01, cut into 400-year eras of 146097 days, and each day of
        // an era maps to a year, a month counted from March, and a day.
        let day_count_from_year_zero_march = unix_seconds.div_euclid(SECONDS_PER_DAY) + 719_468;
        let era_index = day_count_from_year_zero_march.div_euclid(146_097);
        let day_of_era = day_count_from_year_zero_march.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index_from_march = (5 * day_of_year + 2) / 153;
        let day_of_month = day_of_year - (153 * month_index_from_march + 2) / 5 + 1;
        let (month, year) = if month_index_from_march < 10 {
            (month_index_from_march + 3, era_index * 400 + year_of_era)
        } else {
            (
                month_index_from_march - 9,
                era_index * 400 + year_of_era + 1,
            )
        };
        UtcDateTime {
            year,
            month,
            day_of_month,
            second_of_day,
        }
    }

    /// The year as text: four digits from `0` to `9999`, and otherwise the
    /// ISO 8601 expanded form, a sign and at least five digits.
    fn format_year(&self) -> String {
        if (0..=9999).contains(&self.year) {
            format!("{:04}", self.year)
        } else {
            format!("{:+06}", self.year)
        }
    }
}

/// A moment as RFC 3339 UTC text, floored to the whole second:
/// `2025-01-01T00:00:00Z` for 1735689600 seconds after the Unix epoch, and
/// `1969-12-31T23:59:59Z` for half a second before it.
///
/// A year from `0` to `9999` prints as four digits. Any other year prints
/// in the ISO 8601 expanded form, a sign and at least five digits:
/// `+10000-01-01T00:00:00Z`, `-00001-12-31T23:59:59Z`. Every moment a
/// [`SystemTime`] holds formats.
#[must_use]
pub fn format_utc_timestamp(timestamp: SystemTime) -> String {
    let utc_date_time = UtcDateTime::from_system_time(timestamp);
    format!(
        "{}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        utc_date_time.format_year(),
        utc_date_time.month,
        utc_date_time.day_of_month,
        utc_date_time.second_of_day / 3_600,
        utc_date_time.second_of_day / 60 % 60,
        utc_date_time.second_of_day % 60
    )
}

/// A moment as a basic ISO 8601 UTC stamp, which holds no `:` and no `-`,
/// floored to the whole second: `20261127T100000Z` for 2026-11-27 10:00:00
/// UTC. The year follows the rule of [`format_utc_timestamp`].
#[must_use]
pub fn format_utc_basic_stamp(timestamp: SystemTime) -> String {
    let utc_date_time = UtcDateTime::from_system_time(timestamp);
    format!(
        "{}{:02}{:02}T{:02}{:02}{:02}Z",
        utc_date_time.format_year(),
        utc_date_time.month,
        utc_date_time.day_of_month,
        utc_date_time.second_of_day / 3_600,
        utc_date_time.second_of_day / 60 % 60,
        utc_date_time.second_of_day % 60
    )
}

/// The moment a basic stamp of [`format_utc_basic_stamp`] names, for a
/// four-digit year: `20261127T100000Z` → 2026-11-27 10:00:00 UTC.
///
/// `None` for any other text: a length other than 16 bytes, a character out
/// of place, a month outside `1` to `12`, a day the month does not have,
/// an hour past `23`, or a minute or second past `59`.
#[must_use]
pub fn parse_utc_basic_stamp(stamp_text: &str) -> Option<SystemTime> {
    let stamp_bytes = stamp_text.as_bytes();
    if stamp_bytes.len() != 16 || stamp_bytes[8] != b'T' || stamp_bytes[15] != b'Z' {
        return None;
    }
    let read_number = |digit_range: std::ops::Range<usize>| -> Option<i128> {
        let mut number: i128 = 0;
        for &digit_byte in &stamp_bytes[digit_range] {
            if !digit_byte.is_ascii_digit() {
                return None;
            }
            number = number * 10 + i128::from(digit_byte - b'0');
        }
        Some(number)
    };
    let year = read_number(0..4)?;
    let month = read_number(4..6)?;
    let day_of_month = read_number(6..8)?;
    let hour = read_number(9..11)?;
    let minute = read_number(11..13)?;
    let second = read_number(13..15)?;
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let is_leap_year = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let day_count_in_month = match month {
        2 if is_leap_year => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=day_count_in_month).contains(&day_of_month) {
        return None;
    }

    // Howard Hinnant's `days_from_civil`, the inverse of the conversion in
    // [`UtcDateTime::from_system_time`].
    let year_from_march = if month <= 2 { year - 1 } else { year };
    let era_index = year_from_march.div_euclid(400);
    let year_of_era = year_from_march.rem_euclid(400);
    let month_index_from_march = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index_from_march + 2) / 5 + day_of_month - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let day_count_since_epoch = era_index * 146_097 + day_of_era - 719_468;
    let unix_seconds =
        day_count_since_epoch * SECONDS_PER_DAY + hour * 3_600 + minute * 60 + second;
    if unix_seconds >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(unix_seconds).ok()?))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(u64::try_from(-unix_seconds).ok()?))
    }
}

#[cfg(test)]
mod tests;
