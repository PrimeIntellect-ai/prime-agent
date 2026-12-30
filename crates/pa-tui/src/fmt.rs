//! Shared formatting policies used by multiple pa-tui surfaces.

/// Bash duration cell: integer milliseconds, truncated tenths, then total minutes.
pub(crate) fn duration_ms_compact(duration_ms: Option<u64>) -> String {
    let Some(ms) = duration_ms else {
        return "\u{2014}".to_string();
    };
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let total_seconds = ms / 1_000;
    if total_seconds < 60 {
        return format!("{total_seconds}.{}s", (ms % 1_000) / 100);
    }
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{minutes}m {seconds:02}s")
}

/// Ipython duration: round the millisecond branch, then show tenths of a second.
pub(crate) fn duration_f64_short(duration_ms: f64) -> String {
    if duration_ms < 1000.0 {
        format!("{}ms", duration_ms.round())
    } else {
        format!("{:.1}s", duration_ms / 1000.0)
    }
}

/// Factory duration: floor milliseconds to seconds and use compact hour/minute forms.
pub(crate) fn duration_hms(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

/// Compact token count with the pa-tui threshold and rounding policy.
#[must_use]
pub fn token_count(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    if count < 10_000 {
        return format!("{:.1}k", count as f64 / 1_000.0);
    }
    if count < 1_000_000 {
        return format!("{}k", (count as f64 / 1_000.0).round() as u64);
    }
    if count < 10_000_000 {
        return format!("{:.1}M", count as f64 / 1_000_000.0);
    }
    format!("{}M", (count as f64 / 1_000_000.0).round() as u64)
}

/// Rust fixed-point dollar display used by the top bar and agents table.
pub(crate) fn cost_usd_two_decimals(cost: f64) -> String {
    format!("${cost:.2}")
}

/// Preallocated comma grouping for unsigned decimal numbers.
#[must_use]
pub fn grouped_u64(value: u64) -> String {
    let raw = value.to_string();
    let mut grouped = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, digit) in raw.char_indices() {
        if index > 0 && (raw.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Cut an ISO-shaped timestamp to the first 16 bytes, retaining raw-input fallback behavior.
#[must_use]
pub fn timestamp_iso_short(value: &str) -> String {
    let Some(cut) = value.get(..16) else {
        return value.to_string();
    };
    let formatted = cut.replacen('T', " ", 1);
    if formatted.contains(' ') && formatted.len() == 16 {
        formatted
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cost_usd_two_decimals, duration_f64_short, duration_hms, duration_ms_compact, grouped_u64,
        timestamp_iso_short, token_count,
    };

    #[test]
    fn duration_policies_remain_distinct() {
        assert_eq!(duration_ms_compact(Some(1_999)), "1.9s");
        assert_eq!(duration_f64_short(1_999.0), "2.0s");
        assert_eq!(duration_f64_short(999.5), "1000ms");
        assert_eq!(duration_hms(1_999), "1s");
        assert_eq!(duration_ms_compact(Some(3_600_000)), "60m 00s");
        assert_eq!(duration_hms(3_600_000), "1h00m");
        assert_eq!(duration_ms_compact(None), "—");
    }

    #[test]
    fn shared_number_and_timestamp_shapes_are_stable() {
        assert_eq!(token_count(9_999), "10.0k");
        assert_eq!(token_count(999_999), "1000k");
        assert_eq!(cost_usd_two_decimals(0.125), "$0.12");
        assert_eq!(grouped_u64(1_234_567), "1,234,567");
        assert_eq!(
            timestamp_iso_short("2026-01-02T03:04:05.000Z"),
            "2026-01-02 03:04"
        );
        assert_eq!(timestamp_iso_short("not a date"), "not a date");
    }
}
