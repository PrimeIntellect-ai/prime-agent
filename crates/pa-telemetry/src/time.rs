//! Millisecond-epoch to ISO-8601 (UTC) formatting, no time crate.
//!
//! Telemetry timestamps are stored as epoch milliseconds and rendered as
//! `YYYY-MM-DDTHH:MM:SS.mmmZ` (JS `toISOString`) for the analytics `timestamp`
//! field and the local JSONL mirror.

use pa_types::time::{epoch_millis, iso_from_unix_ms};

/// Milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EpochMs(pub u64);

impl EpochMs {
    /// Current wall-clock time.
    pub fn now() -> Self {
        let millis = epoch_millis(std::time::SystemTime::now()).map_or(0, |millis| {
            u64::try_from(millis).expect("millis since epoch fit in u64")
        });
        Self(millis)
    }

    /// ISO-8601 UTC with millisecond precision, e.g. `2026-09-17T12:34:56.789Z`.
    pub fn iso8601(self) -> String {
        iso_from_unix_ms(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_instants() {
        assert_eq!(
            EpochMs(1_790_700_705_951).iso8601(),
            "2026-09-29T16:51:45.951Z"
        );
        // 2100-01-01T00:00:00.000Z (century non-leap year)
        assert_eq!(
            EpochMs(4_102_444_800_000).iso8601(),
            "2100-01-01T00:00:00.000Z"
        );
        // 2000-02-29T12:00:00.500Z (leap day)
        assert_eq!(
            EpochMs(951_825_600_500).iso8601(),
            "2000-02-29T12:00:00.500Z"
        );
        // 1969-12-31 is out of range (unsigned); clamp boundary is the epoch itself.
        assert_eq!(EpochMs(86_399_999).iso8601(), "1970-01-01T23:59:59.999Z");
    }
}
