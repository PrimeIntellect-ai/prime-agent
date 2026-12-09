#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EpochMs(pub u64);

impl EpochMs {
    pub fn now() -> Self {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| {
                u64::try_from(d.as_millis()).expect("millis since epoch fit in u64")
            });
        Self(millis)
    }

    pub fn iso8601(self) -> String {
        let total_secs = self.0 / 1000;
        let millis = self.0 % 1000;
        let days = total_secs / 86_400;
        let secs_of_day = total_secs % 86_400;
        let days_since_epoch = i64::try_from(days).expect("days since epoch fit in i64");
        let (year, month, day) = civil_from_days(days_since_epoch);
        let (hour, minute, second) = (
            secs_of_day / 3600,
            (secs_of_day / 60) % 60,
            secs_of_day % 60,
        );
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    let month = u32::try_from(m).expect("month of a civil date is 1..=12");
    let day = u32::try_from(d).expect("day of a civil date is 1..=31");
    (year, month, day)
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
        assert_eq!(
            EpochMs(4_102_444_800_000).iso8601(),
            "2100-01-01T00:00:00.000Z"
        );
        assert_eq!(
            EpochMs(951_825_600_500).iso8601(),
            "2000-02-29T12:00:00.500Z"
        );
        assert_eq!(EpochMs(86_399_999).iso8601(), "1970-01-01T23:59:59.999Z");
    }
}
