//! Byte counts written for a person to read, in decimal units.

/// The decimal units after bytes, each 1000 times the one before it, up to
/// petabytes.
const BYTE_UNIT_NAMES: [&str; 5] = ["kB", "MB", "GB", "TB", "PB"];

/// The bytes in one exabyte: 10^18.
const EXABYTE_BYTE_COUNT: u128 = 1_000_000_000_000_000_000;

/// `byte_count` in the smallest decimal unit that shows it in fewer than four
/// digits before the point: one decimal place below 100 of the unit, none from
/// 100, and bytes as a whole number. A half rounds up.
///
/// - `512` → `512 B`
/// - `2_400_000` → `2.4 MB`
/// - `312_000_000` → `312 MB`
/// - `999_950` → `1.0 MB`
/// - `u64::MAX` → `18.4 EB`
#[must_use]
pub fn format_byte_count(byte_count: u64) -> String {
    if byte_count < 1000 {
        return format!("{byte_count} B");
    }
    let byte_count = u128::from(byte_count);
    let mut unit_byte_count: u128 = 1;
    for unit_name in BYTE_UNIT_NAMES {
        unit_byte_count *= 1000;
        let tenth_count = (byte_count * 10 + unit_byte_count / 2) / unit_byte_count;
        if tenth_count < 1000 {
            return format!("{}.{} {unit_name}", tenth_count / 10, tenth_count % 10);
        }
        let whole_count = (byte_count + unit_byte_count / 2) / unit_byte_count;
        if whole_count < 1000 {
            return format!("{whole_count} {unit_name}");
        }
    }
    let tenth_count = (byte_count * 10 + EXABYTE_BYTE_COUNT / 2) / EXABYTE_BYTE_COUNT;
    format!("{}.{} EB", tenth_count / 10, tenth_count % 10)
}

#[cfg(test)]
mod tests;
