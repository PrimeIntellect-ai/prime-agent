use pa_types::incident::{
    collect_incident_events, collect_worker_pid_map, compute_incident_anomalies,
    latest_incident_stall_timeout_by_subject, parse_incident_log_line, IncidentEvent,
    IncidentLogEntry, IncidentSeverity,
};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const INCIDENT_NOTICE_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

pub const INCIDENT_NOTICE_TAIL_BYTES: u64 = 512 * 1024;

pub const INCIDENT_NOTICE_MAX_WINDOW_ENTRIES: usize = 20_000;

pub const INCIDENT_NOTICE_POLL_INTERVAL_MS: u64 = 30_000;

pub const INCIDENT_NOTICE_POINTER: &str = "— run prime-agent incident for the timeline";

const NEWLINE_BYTE: u8 = 0x0a;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncidentNoticeKind {
    WorkerCrash,
    TimeoutBurst,
    UpdateRestart,
}

impl IncidentNoticeKind {
    #[must_use]
    pub fn key_prefix(self) -> &'static str {
        match self {
            IncidentNoticeKind::WorkerCrash => "worker-crash",
            IncidentNoticeKind::TimeoutBurst => "timeout-burst",
            IncidentNoticeKind::UpdateRestart => "update-restart",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentNotice {
    pub kind: IncidentNoticeKind,
    pub key: String,
    pub severity: IncidentSeverity,
    pub subject: String,
    pub time_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct IncidentNoticeState {
    pub entries: Vec<IncidentLogEntry>,
    pub log_offset: Option<u64>,
    pub log_file_id: Option<String>,
    pub dismissed_horizons: HashMap<String, i64>,
    pub notice: Option<IncidentNotice>,
}

impl IncidentNoticeState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[must_use]
pub fn format_incident_notice_time(time_ms: i64, now_ms: i64) -> String {
    let (time, (year, month, day)) = notice_parts(time_ms);
    let (_, (now_year, now_month, now_day)) = notice_parts(now_ms);
    if year == now_year && month == now_month && day == now_day {
        return time;
    }
    if year == now_year {
        return format!("{month}/{day} {time}");
    }
    format!("{}/{month}/{day} {time}", year % 100)
}

fn notice_parts(ms: i64) -> (String, (i64, u32, u32)) {
    let days = ms.div_euclid(86_400_000);
    let secs_of_day = ms.rem_euclid(86_400_000) / 1_000;
    let (year, month, day) = civil_from_days(days);
    (
        format!("{:02}:{:02}", secs_of_day / 3_600, secs_of_day / 60 % 60),
        (year, month, day),
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month as u32, day as u32)
}

fn create_notice(
    kind: IncidentNoticeKind,
    severity: IncidentSeverity,
    subject: &str,
    time_ms: i64,
    text: String,
) -> IncidentNotice {
    IncidentNotice {
        kind,
        key: format!("{}|{subject}", kind.key_prefix()),
        severity,
        subject: subject.to_string(),
        time_ms,
        text,
    }
}

#[must_use]
pub fn derive_incident_notices(entries: &[IncidentLogEntry], now_ms: i64) -> Vec<IncidentNotice> {
    let since_ms = now_ms - INCIDENT_NOTICE_WINDOW_MS;
    let windowed: Vec<IncidentLogEntry> = entries
        .iter()
        .filter(|entry| entry.time_ms >= since_ms && entry.time_ms <= now_ms)
        .cloned()
        .collect();
    let worker_pids = collect_worker_pid_map(&windowed);
    let mut events = collect_incident_events(&windowed, &worker_pids);
    events.sort_by_key(|event: &IncidentEvent| event.time_ms);
    let mut notices: Vec<IncidentNotice> = Vec::new();
    for event in &events {
        if event.event_class == "worker-crash" {
            notices.push(create_notice(
                IncidentNoticeKind::WorkerCrash,
                event.severity,
                &event.subject,
                event.time_ms,
                format!(
                    "{} crashed at {}",
                    event.subject,
                    format_incident_notice_time(event.time_ms, now_ms)
                ),
            ));
        }
    }
    let latest_stall_timeout_by_subject = latest_incident_stall_timeout_by_subject(&events);
    for anomaly in compute_incident_anomalies(&events) {
        if anomaly.summary.contains("command timeouts") {
            let latest_timeout_ms = latest_stall_timeout_by_subject
                .get(&anomaly.subject)
                .copied()
                .unwrap_or(anomaly.time_ms);
            notices.push(create_notice(
                IncidentNoticeKind::TimeoutBurst,
                anomaly.severity,
                &anomaly.subject,
                latest_timeout_ms,
                anomaly.summary,
            ));
        }
    }
    let mut started_subjects: Vec<&str> = Vec::new();
    for event in &events {
        if event.event_class != "supervisor-start" || event.severity != IncidentSeverity::Info {
            continue;
        }
        if started_subjects.contains(&event.subject.as_str()) {
            notices.push(create_notice(
                IncidentNoticeKind::UpdateRestart,
                event.severity,
                &event.subject,
                event.time_ms,
                format!(
                    "daemon restarted for update at {}",
                    format_incident_notice_time(event.time_ms, now_ms)
                ),
            ));
        } else {
            started_subjects.push(&event.subject);
        }
    }
    notices
}

#[must_use]
pub fn select_incident_notice(notices: &[IncidentNotice]) -> Option<IncidentNotice> {
    let mut best: Option<&IncidentNotice> = None;
    for notice in notices {
        let better = best.is_none_or(|best| {
            notice.severity.rank() > best.severity.rank()
                || (notice.severity.rank() == best.severity.rank() && notice.time_ms > best.time_ms)
        });
        if better {
            best = Some(notice);
        }
    }
    best.cloned()
}

#[must_use]
pub fn is_incident_notice_dismissed<S: std::hash::BuildHasher + Default>(
    notice: &IncidentNotice,
    horizons: &HashMap<String, i64, S>,
) -> bool {
    horizons
        .get(&notice.key)
        .is_some_and(|horizon| notice.time_ms <= *horizon)
}

pub fn dismiss_incident_notice_state(state: &mut IncidentNoticeState) -> bool {
    let Some(notice) = state.notice.clone() else {
        return false;
    };
    let horizon = state
        .dismissed_horizons
        .get(&notice.key)
        .copied()
        .unwrap_or(0)
        .max(notice.time_ms);
    state.dismissed_horizons.insert(notice.key, horizon);
    state.notice = None;
    true
}

fn same_incident_notice(a: Option<&IncidentNotice>, b: Option<&IncidentNotice>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.key == b.key && a.time_ms == b.time_ms && a.text == b.text,
        (None, None) => true,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IncidentLogChunk {
    lines: Vec<String>,
    next_offset: u64,
    file_id: Option<String>,
}

fn read_incident_log_lines(
    log_path: &Path,
    previous_offset: Option<u64>,
    previous_file_id: Option<&str>,
    include_final_partial_line: bool,
) -> Option<IncidentLogChunk> {
    let mut file = std::fs::File::open(log_path).ok()?;
    let stats = file.metadata().ok()?;
    let file_id = file_identity(&stats);
    let rotated =
        previous_file_id.is_some_and(|id| file_id.as_deref().is_some_and(|current| current != id));
    let retailed = previous_offset.is_none()
        || rotated
        || previous_offset.is_some_and(|offset| offset > stats.len())
        || stats.len() - previous_offset.unwrap_or(0) > INCIDENT_NOTICE_TAIL_BYTES;
    let start = if retailed {
        stats.len().saturating_sub(INCIDENT_NOTICE_TAIL_BYTES)
    } else {
        previous_offset.unwrap_or(0)
    };
    if start >= stats.len() {
        return Some(IncidentLogChunk {
            lines: Vec::new(),
            next_offset: stats.len(),
            file_id,
        });
    }
    let mut buffer = vec![0u8; (stats.len() - start) as usize];
    let mut read = move |buffer: &mut [u8], offset: u64| -> Option<usize> {
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return None,
            }
        }
        Some(filled)
    };
    let bytes_read = read(&mut buffer, start)?;
    let mut line_start = 0usize;
    if retailed && start > 0 {
        let mut preceding = [0u8; 1];
        let begins_mid_line = read(&mut preceding, start - 1)? != 1 || preceding[0] != NEWLINE_BYTE;
        if begins_mid_line {
            let Some(first_newline) = buffer[..bytes_read]
                .iter()
                .position(|byte| *byte == NEWLINE_BYTE)
            else {
                return Some(IncidentLogChunk {
                    lines: Vec::new(),
                    next_offset: start,
                    file_id,
                });
            };
            line_start = first_newline + 1;
        }
    }
    let mut end = bytes_read;
    if !include_final_partial_line && end > 0 && buffer[end - 1] != NEWLINE_BYTE {
        let last_newline = buffer[..bytes_read]
            .iter()
            .rposition(|byte| *byte == NEWLINE_BYTE);
        let Some(last_newline) = last_newline.filter(|newline| *newline >= line_start) else {
            return Some(IncidentLogChunk {
                lines: Vec::new(),
                next_offset: start,
                file_id,
            });
        };
        end = last_newline + 1;
    }
    let lines: Vec<String> = String::from_utf8_lossy(&buffer[line_start..end])
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    Some(IncidentLogChunk {
        lines,
        next_offset: start + end as u64,
        file_id,
    })
}

#[cfg(unix)]
fn file_identity(stats: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("{}:{}", stats.dev(), stats.ino()))
}

#[cfg(not(unix))]
fn file_identity(_stats: &std::fs::Metadata) -> Option<String> {
    None
}

fn merge_incident_windowed_entries(
    entries: &[IncidentLogEntry],
    parsed: &[IncidentLogEntry],
    since_ms: i64,
) -> Vec<IncidentLogEntry> {
    if entries.is_empty() && parsed.is_empty() {
        return Vec::new();
    }
    let mut merged: Vec<IncidentLogEntry> = entries.iter().chain(parsed.iter()).cloned().collect();
    merged.sort_by_key(|entry| entry.time_ms);
    let mut windowed: Vec<IncidentLogEntry> = merged
        .into_iter()
        .filter(|entry| entry.time_ms >= since_ms)
        .collect();
    if windowed.len() > INCIDENT_NOTICE_MAX_WINDOW_ENTRIES {
        let excess = windowed.len() - INCIDENT_NOTICE_MAX_WINDOW_ENTRIES;
        windowed.drain(..excess);
    }
    windowed
}

pub fn refresh_incident_notice_state(
    state: &mut IncidentNoticeState,
    log_path: &Path,
    now_ms: i64,
) -> bool {
    let first_read = state.log_offset.is_none() && state.log_file_id.is_none();
    let chunk = read_incident_log_lines(
        log_path,
        state.log_offset,
        state.log_file_id.as_deref(),
        false,
    );
    let since_ms = now_ms - INCIDENT_NOTICE_WINDOW_MS;
    let parse_windowed_lines = |lines: &[String]| -> Vec<IncidentLogEntry> {
        lines
            .iter()
            .filter_map(|line| parse_incident_log_line(line))
            .filter(|entry| entry.time_ms >= since_ms && entry.time_ms <= now_ms)
            .collect()
    };
    let mut parsed: Vec<IncidentLogEntry> = Vec::new();
    if let Some(chunk) = chunk {
        let chunk_id = chunk.file_id.clone();
        if first_read {
            let rotated = read_incident_log_lines(&rotated_path(log_path), None, None, true);
            if let Some(rotated) = rotated.filter(|rotated| rotated.file_id != chunk_id) {
                parsed = parse_windowed_lines(&rotated.lines);
            }
        } else if state
            .log_file_id
            .as_ref()
            .is_some_and(|previous_id| chunk_id.as_ref() != Some(previous_id))
        {
            let rotated_tail = read_incident_log_lines(
                &rotated_path(log_path),
                state.log_offset,
                state.log_file_id.as_deref(),
                true,
            );
            if let Some(rotated_tail) = rotated_tail {
                parsed = parse_windowed_lines(&rotated_tail.lines);
            }
        }
        parsed.extend(parse_windowed_lines(&chunk.lines));
        state.log_offset = Some(chunk.next_offset);
        state.log_file_id = chunk_id;
    }
    let previous = state.notice.clone();
    state.entries = merge_incident_windowed_entries(&state.entries, &parsed, since_ms);
    let notices = derive_incident_notices(&state.entries, now_ms);
    state.notice = select_incident_notice(
        &notices
            .iter()
            .filter(|notice| !is_incident_notice_dismissed(notice, &state.dismissed_horizons))
            .cloned()
            .collect::<Vec<_>>(),
    );
    !same_incident_notice(previous.as_ref(), state.notice.as_ref())
}

fn rotated_path(log_path: &Path) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{}.old", log_path.display()))
}

#[cfg(test)]
#[path = "incident_notice_tests.rs"]
mod tests;
