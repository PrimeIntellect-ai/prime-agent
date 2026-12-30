//! Shared Unix-epoch clock conversion and proleptic Gregorian calendar math.

use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

/// Milliseconds since the Unix epoch, or the original clock error before it.
///
/// # Errors
///
/// Returns the `SystemTime` error when `time` precedes the Unix epoch.
#[inline]
pub fn epoch_millis(time: SystemTime) -> Result<u128, SystemTimeError> {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
}

/// Milliseconds since the Unix epoch, truncating sub-millisecond precision.
#[inline]
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "The existing clock API truncates the raw millisecond count to its u64 timestamp."
)]
pub fn now_ms() -> u64 {
    epoch_millis(SystemTime::now()).map_or(0, |millis| millis as u64)
}

/// Convert days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`.
#[inline]
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "The civil-date algorithm guarantees the computed month and day are positive u32 values."
)]
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year_of_era = yoe + era * 400;
    let day_of_year = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = (if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    }) as u32;
    let year = if month <= 2 {
        year_of_era + 1
    } else {
        year_of_era
    };
    (year, month, day)
}

/// Convert a proleptic Gregorian date to days since 1970-01-01.
///
/// This is arithmetic, not validation; callers own month and day range checks.
#[inline]
#[must_use]
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let month = i64::from(month);
    let day = i64::from(day);
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Format unsigned Unix milliseconds as an ISO-8601 UTC timestamp.
#[inline]
#[must_use]
#[allow(
    clippy::cast_possible_wrap,
    reason = "Every u64 millisecond timestamp is fewer than i64::MAX seconds after the epoch."
)]
pub fn iso_from_unix_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let millis = ms % 1000;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{civil_from_days, days_from_civil, epoch_millis, iso_from_unix_ms};

    #[test]
    fn epoch_millis_preserves_clock_error_and_truncates_fractional_milliseconds() {
        assert_eq!(epoch_millis(UNIX_EPOCH).expect("epoch is valid"), 0);
        assert_eq!(
            epoch_millis(UNIX_EPOCH + Duration::from_nanos(1)).expect("post-epoch time is valid"),
            0
        );
        assert_eq!(
            epoch_millis(UNIX_EPOCH + Duration::from_micros(1_234_567))
                .expect("post-epoch time is valid"),
            1_234
        );
        assert!(epoch_millis(UNIX_EPOCH - Duration::from_millis(1)).is_err());
    }

    #[test]
    fn civil_math_handles_epoch_negative_years_leap_rules_and_era_boundaries() {
        let dates = [
            ((1970, 1, 1), 0),
            ((1969, 12, 31), -1),
            ((0, 1, 1), -719_528),
            ((-400, 1, 1), -865_625),
            ((1569, 12, 31), -146_098),
            ((1570, 1, 1), -146_097),
            ((1570, 1, 2), -146_096),
            ((1900, 3, 1), -25_508),
            ((2000, 2, 29), 11_016),
            ((2000, 3, 1), 11_017),
            ((2100, 3, 1), 47_541),
            ((2370, 1, 1), 146_097),
            ((2400, 2, 29), 157_113),
        ];
        for ((year, month, day), days) in dates {
            assert_eq!(days_from_civil(year, month, day), days);
            assert_eq!(civil_from_days(days), (year, month, day));
        }

        for days in [
            -146_098, -146_097, -146_096, -1, 0, 1, 146_096, 146_097, 146_098,
        ] {
            let date = civil_from_days(days);
            assert_eq!(days_from_civil(date.0, date.1, date.2), days);
        }
    }

    #[test]
    fn days_from_civil_normalizes_zero_month_and_day() {
        assert_eq!(days_from_civil(2026, 0, 1), days_from_civil(2025, 12, 1));
        assert_eq!(days_from_civil(2026, 1, 0), days_from_civil(2025, 12, 31));
    }

    #[test]
    fn unsigned_iso_formatter_keeps_millisecond_precision() {
        assert_eq!(iso_from_unix_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_from_unix_ms(1_709_251_199_999),
            "2024-02-29T23:59:59.999Z"
        );
        assert_eq!(iso_from_unix_ms(u64::MAX), "584556019-04-03T14:25:51.615Z");
    }
}
