//! Wake-sleep refinement trigger: when a background refinement pass should
//! run, and the durable watermark that counts trajectory volume between
//! passes.
//!
//! [`decide`] is the whole rule. [`Watermark`] is the state it reads, saved
//! as JSON under the global harness dir. [`measure_volume`] counts the volume
//! from the session logs, and [`observe`] puts the three together without
//! changing any state. [`gate`] reads the `wakeSleep` opt-in (off by default).

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

pub const WATERMARK_FILE_NAME: &str = "wake_sleep_watermark.json";

/// A pass is due once any one of these accumulates since the last pass.
pub const TURN_THRESHOLD: u64 = 1_000;
pub const SESSION_THRESHOLD: u64 = 6;
pub const BYTE_THRESHOLD: u64 = 8 * 1024 * 1024;

const MINUTE_MS: i64 = 60 * 1_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Minimum gap between two passes, whatever the volume.
pub const PASS_FLOOR_MS: i64 = 2 * HOUR_MS;
/// With no pass for this long, one pass runs even on no volume.
pub const IDLE_FLOOR_MS: i64 = 3 * DAY_MS;
/// Quiet hours run from 22:00 to 08:00 local time.
const QUIET_START_MINUTE: i64 = 22 * 60;
const QUIET_END_MINUTE: i64 = 8 * 60;
/// In quiet hours only volume at this multiple of a threshold runs now.
const QUIET_OVERRIDE_FACTOR: u64 = 2;

/// Trajectory volume: assistant turns, distinct sessions, and log bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Volume {
    pub turns: u64,
    pub sessions: u64,
    pub bytes: u64,
}

impl Volume {
    fn plus(self, other: Volume) -> Volume {
        Volume {
            turns: self.turns.saturating_add(other.turns),
            sessions: self.sessions.saturating_add(other.sessions),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    /// The first threshold met at `factor` times its value, as a reason.
    fn crossed(self, factor: u64) -> Option<String> {
        let turns = TURN_THRESHOLD.saturating_mul(factor);
        let sessions = SESSION_THRESHOLD.saturating_mul(factor);
        let bytes = BYTE_THRESHOLD.saturating_mul(factor);
        if self.turns >= turns {
            Some(format!("{} turns >= {turns}", self.turns))
        } else if self.sessions >= sessions {
            Some(format!("{} sessions >= {sessions}", self.sessions))
        } else if self.bytes >= bytes {
            Some(format!("{} bytes >= {bytes}", self.bytes))
        } else {
            None
        }
    }
}

/// What the trigger should do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// A threshold is met: run a pass.
    Run { reason: String },
    /// A pass is due but falls in quiet hours: run it at `until_ms`.
    Defer { until_ms: i64, reason: String },
    /// No pass is due.
    NotYet { reason: String },
    /// No pass for the idle floor: run one pass on whatever volume exists.
    IdleFloor { reason: String },
}

impl Decision {
    /// Whether this decision starts a pass (and so resets the watermark).
    #[must_use]
    pub fn starts_pass(&self) -> bool {
        match self {
            Decision::Run { .. } | Decision::IdleFloor { .. } => true,
            Decision::Defer { .. } | Decision::NotYet { .. } => false,
        }
    }
}

/// The trigger rule. `watermark` holds the volume accumulated since the last
/// pass, `volume` the volume observed since the last check, and
/// `utc_offset_minutes` the local zone's offset for the quiet hours.
///
/// | condition (checked in order)                   | decision    |
/// |------------------------------------------------|-------------|
/// | under 2 h since the last pass                  | `NotYet`    |
/// | a threshold met, quiet hours, under 2x         | `Defer` 08:00 |
/// | a threshold met                                | `Run`       |
/// | 3 days since the last pass, quiet hours        | `Defer` 08:00 |
/// | 3 days since the last pass                     | `IdleFloor` |
/// | otherwise                                      | `NotYet`    |
#[must_use]
pub fn decide(
    watermark: &Watermark,
    volume: Volume,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> Decision {
    let total = watermark.pending().plus(volume);
    let since_pass_ms = now_ms.saturating_sub(watermark.last_pass_at_ms).max(0);
    let quiet_until = quiet_hours_end(now_ms, utc_offset_minutes);

    if since_pass_ms < PASS_FLOOR_MS {
        let minutes = since_pass_ms / MINUTE_MS;
        return Decision::NotYet {
            reason: format!("2 h floor: last pass {minutes} min ago"),
        };
    }
    if let Some(crossed) = total.crossed(1) {
        return match (quiet_until, total.crossed(QUIET_OVERRIDE_FACTOR)) {
            (Some(until_ms), None) => Decision::Defer {
                until_ms,
                reason: format!("{crossed}, deferred past quiet hours"),
            },
            (Some(_), Some(doubled)) => Decision::Run {
                reason: format!("{doubled} overrides quiet hours"),
            },
            (None, _) => Decision::Run { reason: crossed },
        };
    }
    if since_pass_ms >= IDLE_FLOOR_MS {
        let days = since_pass_ms / DAY_MS;
        return match quiet_until {
            Some(until_ms) => Decision::Defer {
                until_ms,
                reason: format!("idle floor: no pass for {days} days, deferred past quiet hours"),
            },
            None => Decision::IdleFloor {
                reason: format!("idle floor: no pass for {days} days"),
            },
        };
    }
    Decision::NotYet {
        reason: "below every threshold".to_owned(),
    }
}

/// When `now_ms` falls in local quiet hours, the epoch ms of the next 08:00.
fn quiet_hours_end(now_ms: i64, utc_offset_minutes: i32) -> Option<i64> {
    let offset_ms = i64::from(utc_offset_minutes).saturating_mul(MINUTE_MS);
    let local_ms = now_ms.saturating_add(offset_ms);
    let minute_of_day = local_ms.rem_euclid(DAY_MS) / MINUTE_MS;
    let local_midnight = local_ms.saturating_sub(local_ms.rem_euclid(DAY_MS));
    let end_local = if minute_of_day >= QUIET_START_MINUTE {
        local_midnight.saturating_add(DAY_MS + QUIET_END_MINUTE * MINUTE_MS)
    } else if minute_of_day < QUIET_END_MINUTE {
        local_midnight.saturating_add(QUIET_END_MINUTE * MINUTE_MS)
    } else {
        return None;
    };
    Some(end_local.saturating_sub(offset_ms))
}

/// The durable trigger state: the last pass time and the volume accumulated
/// since then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Watermark {
    /// Epoch ms of the last pass, or of the first observation before any pass.
    #[serde(rename = "lastPassAt")]
    pub last_pass_at_ms: i64,
    pub turns: u64,
    pub sessions: u64,
    pub bytes: u64,
}

impl Watermark {
    /// Zero counters, with the idle clock starting at `now_ms`.
    #[must_use]
    pub fn fresh(now_ms: i64) -> Watermark {
        Watermark {
            last_pass_at_ms: now_ms,
            turns: 0,
            sessions: 0,
            bytes: 0,
        }
    }

    fn pending(self) -> Volume {
        Volume {
            turns: self.turns,
            sessions: self.sessions,
            bytes: self.bytes,
        }
    }

    /// The watermark after `decision`: a pass resets the counters and the
    /// pass time; any other decision adds `volume` to the counters.
    #[must_use]
    pub fn advance(self, volume: Volume, decision: &Decision, now_ms: i64) -> Watermark {
        if decision.starts_pass() {
            return Watermark::fresh(now_ms);
        }
        let total = self.pending().plus(volume);
        Watermark {
            last_pass_at_ms: self.last_pass_at_ms,
            turns: total.turns,
            sessions: total.sessions,
            bytes: total.bytes,
        }
    }

    #[must_use]
    pub fn path(agent_dir: &Path) -> PathBuf {
        super::get_global_harness_state_dir(agent_dir).join(WATERMARK_FILE_NAME)
    }

    /// The saved watermark, or a fresh one at `now_ms` when the file is
    /// missing or unreadable.
    #[must_use]
    pub fn load(agent_dir: &Path, now_ms: i64) -> Watermark {
        std::fs::read_to_string(Watermark::path(agent_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| Watermark::fresh(now_ms))
    }

    /// Atomically write the watermark (temp file + rename).
    ///
    /// # Errors
    ///
    /// Error when the directory cannot be created or the atomic write fails.
    pub fn save(&self, agent_dir: &Path) -> anyhow::Result<PathBuf> {
        let path = Watermark::path(agent_dir);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let content = format!("{}\n", serde_json::to_string_pretty(self)?);
        crate::settings::storage::atomic_write_with(
            &path,
            &content,
            crate::settings::storage::AtomicWriteOptions { fsync: true },
        )?;
        Ok(path)
    }
}

/// The volume in the session logs, and how many logs could not be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeScan {
    pub volume: Volume,
    /// Logs (or the sessions root itself) that could not be listed, opened,
    /// or read; they add nothing to `volume`.
    pub skipped: u64,
}

/// One session log row, reduced to the fields the volume count reads.
#[derive(Deserialize)]
struct LogRow {
    timestamp: Option<String>,
    message: Option<LogMessage>,
}

#[derive(Deserialize)]
struct LogMessage {
    role: Option<String>,
}

/// The volume written to the `*.jsonl` session logs directly under
/// `sessions_root` at or after `since_ms`, by each row's own timestamp:
///
/// - `turns`: rows whose message role is `assistant`;
/// - `sessions`: logs with at least one such row of any kind;
/// - `bytes`: the size of those rows, newline included.
///
/// Logs last modified before `since_ms` are not opened. Each log is read one
/// line at a time. A row that does not parse or has no timestamp adds
/// nothing; a log that cannot be read is counted in `skipped` instead.
#[must_use]
pub fn measure_volume(sessions_root: &Path, since_ms: i64) -> VolumeScan {
    let mut scan = VolumeScan::default();
    let entries = match std::fs::read_dir(sessions_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return scan,
        Err(_) => {
            scan.skipped = 1;
            return scan;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            scan.skipped += 1;
            continue;
        };
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "jsonl")
        {
            continue;
        }
        match measure_log(&path, since_ms) {
            Ok(log) => scan.volume = scan.volume.plus(log),
            Err(_) => scan.skipped += 1,
        }
    }
    scan
}

/// One log's volume at or after `since_ms`; `sessions` is 0 or 1.
fn measure_log(path: &Path, since_ms: i64) -> std::io::Result<Volume> {
    let modified_ms = std::fs::metadata(path)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
    let mut volume = Volume::default();
    if modified_ms < since_ms {
        return Ok(volume);
    }
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let Ok(row) = serde_json::from_slice::<LogRow>(&line) else {
            continue;
        };
        let at_ms = row
            .timestamp
            .as_deref()
            .and_then(crate::cron::parse_iso_millis)
            .and_then(|at| i64::try_from(at).ok());
        if at_ms.is_none_or(|at| at < since_ms) {
            continue;
        }
        volume.sessions = 1;
        volume.bytes += read as u64;
        if row.message.and_then(|message| message.role).as_deref() == Some("assistant") {
            volume.turns += 1;
        }
    }
    Ok(volume)
}

/// The trigger's view at `now_ms`, read without changing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub decision: Decision,
    pub scan: VolumeScan,
}

/// Load the watermark under `agent_dir`, measure the volume in
/// `sessions_root` since its last pass, and decide.
///
/// This neither runs a pass nor saves the watermark: whoever runs the pass
/// saves [`Watermark::fresh`] when it starts. Because the volume is measured
/// from the last pass, the saved counters are expected to be zero; a
/// watermark advanced with [`Watermark::advance`] on a non-pass decision
/// would count that volume twice.
#[must_use]
pub fn observe(
    agent_dir: &Path,
    sessions_root: &Path,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> Observation {
    let watermark = Watermark::load(agent_dir, now_ms);
    let scan = measure_volume(sessions_root, watermark.last_pass_at_ms);
    let decision = decide(&watermark, scan.volume, now_ms, utc_offset_minutes);
    Observation { decision, scan }
}

/// The `wakeSleep` opt-in, read from the GLOBAL settings document
/// (`<agent_dir>/settings.json`) only, like `factory.enabled`: a checked-out
/// project's `.prime/agent/settings.json` never starts background passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// `wakeSleep.enabled` is not `true`: the default, and the reading of a
    /// missing, malformed, or unreadable settings file.
    Off,
    /// Enabled, but `wakeSleep.utcOffsetMinutes` is not an integer: the
    /// quiet hours have no zone, so nothing is decided.
    NoUtcOffset,
    /// Enabled, with the local zone's offset for the quiet hours.
    On { utc_offset_minutes: i32 },
}

/// Read the [`Gate`] from the global settings under `agent_dir`.
#[must_use]
pub fn gate(agent_dir: &Path) -> Gate {
    let document = std::fs::read_to_string(agent_dir.join(super::FACTORY_SETTINGS_FILE_NAME))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let field = |name: &str| {
        document
            .as_ref()
            .and_then(|document| document.get("wakeSleep"))
            .and_then(|block| block.get(name))
    };
    if field("enabled").and_then(serde_json::Value::as_bool) != Some(true) {
        return Gate::Off;
    }
    match field("utcOffsetMinutes")
        .and_then(serde_json::Value::as_i64)
        .and_then(|minutes| i32::try_from(minutes).ok())
    {
        Some(utc_offset_minutes) => Gate::On { utc_offset_minutes },
        None => Gate::NoUtcOffset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-27 12:00 UTC, a Friday noon: outside quiet hours at offset 0.
    const NOON: i64 = 1_795_780_800_000;
    const UTC: i32 = 0;

    fn passed_at(last_pass_at_ms: i64) -> Watermark {
        Watermark::fresh(last_pass_at_ms)
    }

    fn turns(turns: u64) -> Volume {
        Volume {
            turns,
            ..Volume::default()
        }
    }

    #[test]
    fn each_threshold_alone_runs_a_pass() {
        let since = passed_at(NOON - 3 * HOUR_MS);
        let cases = [
            (turns(1_000), "1000 turns >= 1000"),
            (
                Volume {
                    sessions: 6,
                    ..Volume::default()
                },
                "6 sessions >= 6",
            ),
            (
                Volume {
                    bytes: BYTE_THRESHOLD,
                    ..Volume::default()
                },
                "8388608 bytes >= 8388608",
            ),
        ];
        for (volume, reason) in cases {
            assert_eq!(
                decide(&since, volume, NOON, UTC),
                Decision::Run {
                    reason: reason.to_owned()
                }
            );
        }
        assert_eq!(
            decide(&since, turns(999), NOON, UTC),
            Decision::NotYet {
                reason: "below every threshold".to_owned()
            }
        );
    }

    #[test]
    fn accumulated_and_new_volume_add_up() {
        let mut since = passed_at(NOON - 3 * HOUR_MS);
        since.turns = 600;
        assert!(decide(&since, turns(400), NOON, UTC).starts_pass());
    }

    #[test]
    fn the_two_hour_floor_holds_against_any_volume() {
        let since = passed_at(NOON - 2 * HOUR_MS + MINUTE_MS);
        assert_eq!(
            decide(&since, turns(1_000_000), NOON, UTC),
            Decision::NotYet {
                reason: "2 h floor: last pass 119 min ago".to_owned()
            }
        );
        let since = passed_at(NOON - 2 * HOUR_MS);
        assert!(decide(&since, turns(1_000), NOON, UTC).starts_pass());
    }

    #[test]
    fn quiet_hours_defer_to_eight_unless_volume_doubles() {
        // 23:30 local at UTC-8 is 07:30 UTC the next day.
        let pacific = -8 * 60;
        let late = NOON + 19 * HOUR_MS + 30 * MINUTE_MS;
        let eight_next_morning = NOON + 28 * HOUR_MS;
        let since = passed_at(late - 3 * HOUR_MS);
        assert_eq!(
            decide(&since, turns(1_500), late, pacific),
            Decision::Defer {
                until_ms: eight_next_morning,
                reason: "1500 turns >= 1000, deferred past quiet hours".to_owned()
            }
        );
        // 03:00 local defers to 08:00 the same morning.
        let early = late + 3 * HOUR_MS + 30 * MINUTE_MS;
        assert_eq!(
            decide(&since, turns(1_500), early, pacific),
            Decision::Defer {
                until_ms: eight_next_morning,
                reason: "1500 turns >= 1000, deferred past quiet hours".to_owned()
            }
        );
        assert_eq!(
            decide(&since, turns(2_000), late, pacific),
            Decision::Run {
                reason: "2000 turns >= 2000 overrides quiet hours".to_owned()
            }
        );
        // 08:00 local itself is outside quiet hours.
        assert!(decide(&since, turns(1_500), eight_next_morning, pacific).starts_pass());
    }

    #[test]
    fn the_idle_floor_runs_one_pass_after_three_quiet_days() {
        let since = passed_at(NOON - IDLE_FLOOR_MS);
        assert_eq!(
            decide(&since, Volume::default(), NOON, UTC),
            Decision::IdleFloor {
                reason: "idle floor: no pass for 3 days".to_owned()
            }
        );
        let since = passed_at(NOON - IDLE_FLOOR_MS + MINUTE_MS);
        assert!(!decide(&since, Volume::default(), NOON, UTC).starts_pass());
    }

    #[test]
    fn counters_reset_only_when_a_pass_starts() {
        let since = Watermark {
            last_pass_at_ms: NOON - 3 * HOUR_MS,
            turns: 10,
            sessions: 1,
            bytes: 100,
        };
        let volume = Volume {
            turns: 5,
            sessions: 2,
            bytes: 50,
        };
        let held = Decision::NotYet {
            reason: String::new(),
        };
        let deferred = Decision::Defer {
            until_ms: NOON,
            reason: String::new(),
        };
        let accumulated = Watermark {
            last_pass_at_ms: NOON - 3 * HOUR_MS,
            turns: 15,
            sessions: 3,
            bytes: 150,
        };
        assert_eq!(since.advance(volume, &held, NOON), accumulated);
        assert_eq!(since.advance(volume, &deferred, NOON), accumulated);
        let ran = Decision::Run {
            reason: String::new(),
        };
        assert_eq!(since.advance(volume, &ran, NOON), Watermark::fresh(NOON));
    }

    /// One session log line: a message row with `role` at `at_ms`.
    fn message_row(role: &str, at_ms: i64) -> String {
        let at = crate::session::manager::format_iso(at_ms);
        format!(
            r#"{{"type":"message","timestamp":"{at}","message":{{"role":"{role}","content":[]}}}}"#
        ) + "\n"
    }

    fn write_log(dir: &Path, name: &str, rows: &[String]) {
        std::fs::write(dir.join(name), rows.concat()).unwrap();
    }

    /// Rows are timed around a cutoff three hours before NOON, so every
    /// fixture log (written now, after NOON) passes the modified-time check.
    const SINCE: i64 = NOON - 3 * HOUR_MS;

    #[test]
    fn volume_counts_assistant_turns_sessions_and_bytes_since_the_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let model_change = format!(
            r#"{{"type":"model_change","timestamp":"{}","modelId":"m"}}"#,
            crate::session::manager::format_iso(SINCE + 4 * MINUTE_MS)
        ) + "\n";
        let first = [
            message_row("assistant", SINCE - MINUTE_MS),
            message_row("user", SINCE),
            message_row("assistant", SINCE + MINUTE_MS),
            message_row("toolResult", SINCE + 2 * MINUTE_MS),
            message_row("assistant", SINCE + 3 * MINUTE_MS),
            model_change,
        ];
        let second = [
            message_row("assistant", SINCE + 5 * MINUTE_MS),
            message_row("toolResult", SINCE + 6 * MINUTE_MS),
        ];
        write_log(dir.path(), "first.jsonl", &first);
        write_log(dir.path(), "second.jsonl", &second);
        write_log(
            dir.path(),
            "old.jsonl",
            &[message_row("assistant", SINCE - 2 * MINUTE_MS)],
        );
        write_log(
            dir.path(),
            "first.info-cache.json",
            &[message_row("assistant", SINCE + MINUTE_MS)],
        );

        let counted_bytes = first[1..]
            .iter()
            .chain(&second)
            .map(String::len)
            .sum::<usize>();
        assert_eq!(
            measure_volume(dir.path(), SINCE),
            VolumeScan {
                volume: Volume {
                    turns: 3,
                    sessions: 2,
                    bytes: counted_bytes as u64,
                },
                skipped: 0,
            }
        );
    }

    #[test]
    fn an_unreadable_log_is_skipped_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let row = message_row("assistant", SINCE);
        write_log(dir.path(), "readable.jsonl", std::slice::from_ref(&row));
        // A directory named like a log is listed but cannot be read as one.
        std::fs::create_dir(dir.path().join("unreadable.jsonl")).unwrap();
        assert_eq!(
            measure_volume(dir.path(), SINCE),
            VolumeScan {
                volume: Volume {
                    turns: 1,
                    sessions: 1,
                    bytes: row.len() as u64,
                },
                skipped: 1,
            }
        );
    }

    #[test]
    fn observe_decides_without_advancing_the_watermark() {
        let agent_dir = tempfile::tempdir().unwrap();
        let sessions = tempfile::tempdir().unwrap();
        for index in 0..SESSION_THRESHOLD {
            write_log(
                sessions.path(),
                &format!("session-{index}.jsonl"),
                &[message_row("assistant", SINCE + HOUR_MS)],
            );
        }
        let path = Watermark::fresh(SINCE).save(agent_dir.path()).unwrap();
        let saved = std::fs::read(&path).unwrap();

        for _ in 0..2 {
            let observation = observe(agent_dir.path(), sessions.path(), NOON, UTC);
            assert_eq!(
                observation.decision,
                Decision::Run {
                    reason: "6 sessions >= 6".to_owned()
                }
            );
            assert_eq!(std::fs::read(&path).unwrap(), saved);
        }
    }

    #[test]
    fn watermark_round_trips_and_a_missing_or_corrupt_file_starts_clean() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Watermark::load(dir.path(), NOON), Watermark::fresh(NOON));

        let saved = Watermark {
            last_pass_at_ms: NOON - HOUR_MS,
            turns: 7,
            sessions: 2,
            bytes: 4_096,
        };
        let path = saved.save(dir.path()).unwrap();
        assert_eq!(Watermark::load(dir.path(), NOON), saved);
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "lastPassAt": NOON - HOUR_MS, "turns": 7, "sessions": 2, "bytes": 4_096
            })
        );

        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Watermark::load(dir.path(), NOON), Watermark::fresh(NOON));
    }

    #[test]
    fn the_gate_is_off_unless_global_settings_enable_it_with_an_offset() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(gate(dir.path()), Gate::Off);
        let cases = [
            (
                r#"{"wakeSleep": {"enabled": false, "utcOffsetMinutes": 0}}"#,
                Gate::Off,
            ),
            (
                r#"{"wakeSleep": {"enabled": "true", "utcOffsetMinutes": 0}}"#,
                Gate::Off,
            ),
            (r#"{"wakeSleep": [true, -480]}"#, Gate::Off),
            (r#"{"wakeSleep": {"enabled": tru"#, Gate::Off),
            (r#"{"wakeSleep": {"enabled": true}}"#, Gate::NoUtcOffset),
            (
                r#"{"wakeSleep": {"enabled": true, "utcOffsetMinutes": -480}}"#,
                Gate::On {
                    utc_offset_minutes: -480,
                },
            ),
        ];
        for (settings, expected) in cases {
            std::fs::write(dir.path().join("settings.json"), settings).unwrap();
            assert_eq!(gate(dir.path()), expected, "{settings}");
        }
    }
}
