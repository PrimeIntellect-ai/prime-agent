//! Small shared helpers.

use pa_types::time::days_from_civil;
pub use pa_types::time::{iso_from_unix_ms, now_ms};

/// 12-char hex display id (port of `formatSessionDisplayId`): the last 12
/// hex characters of a random UUID.
#[must_use]
pub fn new_display_id() -> String {
    let normalized: String = uuid::Uuid::new_v4().simple().to_string().to_lowercase();
    normalized[(normalized.len() - 12)..].to_string()
}

/// RFC 3339 / ISO 8601 UTC timestamp, matching `new Date().toISOString()`.
#[must_use]
pub fn now_iso() -> String {
    iso_from_unix_ms(now_ms())
}

/// Epoch milliseconds from an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z`, the shape
/// `now_iso` writes and the TS product's `new Date().toISOString()`). `None` for anything else.
pub fn iso_to_unix_ms(iso: &str) -> Option<u64> {
    let bytes = iso.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = iso.get(0..4)?.parse().ok()?;
    let month = iso.get(5..7)?.parse::<u32>().ok()?;
    let day = iso.get(8..10)?.parse::<u32>().ok()?;
    let hour = iso.get(11..13)?.parse::<u32>().ok()?;
    let minute = iso.get(14..16)?.parse::<u32>().ok()?;
    let second = iso.get(17..19)?.parse::<u32>().ok()?;
    let millis: u64 = if bytes.len() > 20 && bytes[19] == b'.' {
        let digits: String = iso[20..].chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        let mut scaled = [b'0'; 3];
        for (slot, digit) in scaled.iter_mut().zip(digits.as_bytes()) {
            *slot = *digit;
        }
        String::from_utf8(scaled.to_vec()).ok()?.parse().ok()?
    } else {
        0
    };
    if !(1..=12).contains(&month) || day == 0 || day > 31 || hour > 23 || minute > 59 || second > 59
    {
        return None;
    }
    // Impossible calendar dates (2026-02-31) read as undatable: the day
    // count would normalize such a day into the next month, fabricating a
    // timestamp that never existed (TS `Date.parse` rejects them too).
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        _ => 28,
    };
    if day > days_in_month {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second);

    if secs < 0 {
        return None;
    }
    Some((secs * 1000 + millis as i64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_known_dates() {
        assert_eq!(iso_from_unix_ms(0), "1970-01-01T00:00:00.000Z");
        // 2026-09-16T00:00:00Z = 1789555200
        assert_eq!(
            iso_from_unix_ms(1_789_516_800_000),
            "2026-09-16T00:00:00.000Z"
        );
        // Leap-day boundary: 2024-02-29T23:59:59.999Z = 1709251199
        assert_eq!(
            iso_from_unix_ms(1_709_251_199_999),
            "2024-02-29T23:59:59.999Z"
        );
    }

    #[test]
    fn iso_rejects_impossible_calendar_dates() {
        assert_eq!(iso_to_unix_ms("2026-02-31T00:00:00Z"), None);
        assert_eq!(iso_to_unix_ms("2023-02-29T00:00:00Z"), None);
        assert_eq!(iso_to_unix_ms("2026-04-31T00:00:00Z"), None);
        // A real leap day still parses: 2024-02-29T00:00:00Z = 1709164800.
        assert_eq!(
            iso_to_unix_ms("2024-02-29T00:00:00Z"),
            Some(1_709_164_800_000)
        );
    }
}
