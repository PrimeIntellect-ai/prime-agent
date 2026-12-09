use super::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatJob {
    pub id: String,
    pub status: String,
    pub source: Option<String>,
    pub delivery_mode: Option<String>,
    pub active_session_id: String,
    pub session_id: String,
    pub label: Option<String>,
    pub prompt: String,
    pub schedule_expression: String,
    pub created_at: String,
    pub next_run_at: Option<String>,
    pub last_error: Option<String>,
    pub run_count: u64,
}

impl HeartbeatJob {
    pub(crate) fn is_active(&self) -> bool {
        self.status == "active"
    }

    pub(crate) fn in_session(&self, active_session_id: Option<&str>, session_id: &str) -> bool {
        (!session_id.is_empty() && self.session_id == session_id)
            || active_session_id
                .is_some_and(|active| !active.is_empty() && self.active_session_id == active)
    }

    fn is_user_created(&self) -> bool {
        self.source.as_deref() == Some("heartbeat")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatEntry {
    pub job: HeartbeatJob,
    pub session_name: Option<String>,
    pub first_message: Option<String>,
}

pub fn parse_heartbeat_job(job: &Value) -> Option<HeartbeatJob> {
    let text = |field: &str| {
        job.get(field)
            .and_then(Value::as_str)
            .map(crate::menu_panel::scrub_controls)
    };
    let id = text("id").filter(|id| !id.is_empty())?;
    Some(HeartbeatJob {
        id,
        status: text("status").unwrap_or_else(|| "active".to_string()),
        source: text("source"),
        delivery_mode: text("deliveryMode"),
        active_session_id: text("activeSessionId").unwrap_or_default(),
        session_id: text("sessionId").unwrap_or_default(),
        label: text("label").filter(|label| !label.trim().is_empty()),
        prompt: text("prompt").unwrap_or_default(),
        schedule_expression: job
            .get("schedule")
            .and_then(|schedule| schedule.get("expression"))
            .and_then(Value::as_str)
            .map(crate::menu_panel::scrub_controls)
            .unwrap_or_default(),
        created_at: text("createdAt").unwrap_or_default(),
        next_run_at: text("nextRunAt"),
        last_error: text("lastError"),
        run_count: job
            .get("runCount")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

pub fn parse_heartbeats(data: &Value) -> Vec<HeartbeatEntry> {
    let Some(rows) = data.get("heartbeats").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let job = parse_heartbeat_job(row.get("job")?)?;
            Some(HeartbeatEntry {
                job,
                session_name: row
                    .get("sessionName")
                    .and_then(Value::as_str)
                    .map(crate::menu_panel::scrub_controls),
                first_message: row
                    .get("firstMessage")
                    .and_then(Value::as_str)
                    .map(crate::menu_panel::scrub_controls),
            })
        })
        .collect()
}

#[must_use]
pub fn scope_heartbeats(
    entries: Vec<HeartbeatEntry>,
    active_session_id: Option<&str>,
    session_id: Option<&str>,
    child_active_session_ids: &[String],
) -> Vec<HeartbeatEntry> {
    let Some(session_id) = session_id else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|entry| {
            entry.job.in_session(active_session_id, session_id)
                || child_active_session_ids.contains(&entry.job.active_session_id)
        })
        .collect()
}

pub fn sort_heartbeats(entries: &mut [HeartbeatEntry]) {
    entries.sort_by(|left, right| {
        let session_order = session_label(left).cmp(&session_label(right));
        if session_order != std::cmp::Ordering::Equal {
            return session_order;
        }
        let source_order = (!left.job.is_user_created()).cmp(&!right.job.is_user_created());
        if source_order != std::cmp::Ordering::Equal {
            return source_order;
        }
        left.job.created_at.cmp(&right.job.created_at)
    });
}

pub fn session_label(entry: &HeartbeatEntry) -> String {
    entry
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(single_line)
        .or_else(|| {
            entry
                .first_message
                .as_deref()
                .map(single_line)
                .filter(|message| !message.is_empty())
        })
        .unwrap_or_else(|| entry.job.session_id.clone())
}

#[must_use]
pub fn source_label(entry: &HeartbeatEntry) -> &'static str {
    if entry.job.is_user_created() {
        "Created by you"
    } else {
        "Created by agent"
    }
}

#[must_use]
pub fn default_heartbeat_name(entry: &HeartbeatEntry) -> &'static str {
    if entry.job.is_user_created() {
        "Your heartbeat"
    } else {
        "Agent-created heartbeat"
    }
}

#[must_use]
pub fn row_primary(entry: &HeartbeatEntry) -> String {
    entry
        .job
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let prompt = single_line(&entry.job.prompt);
            (!prompt.is_empty()).then_some(prompt)
        })
        .unwrap_or_else(|| default_heartbeat_name(entry).to_string())
}

#[must_use]
pub fn dock_heartbeat_items(entries: &[HeartbeatEntry], now_ms: u64) -> Vec<String> {
    let mut active: Vec<&HeartbeatEntry> = entries
        .iter()
        .filter(|entry| entry.job.is_active())
        .collect();
    active.sort_by_key(|entry| {
        entry
            .job
            .next_run_at
            .as_deref()
            .and_then(crate::agents_view_state::iso_to_unix_ms)
            .unwrap_or(i64::MAX)
    });
    active
        .iter()
        .map(|entry| {
            format!(
                "{} {}",
                next_run_label(entry.job.next_run_at.as_deref(), now_ms),
                row_primary(entry)
            )
        })
        .collect()
}

#[must_use]
pub fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[must_use]
pub fn format_timestamp(value: &str) -> String {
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

#[must_use]
pub fn next_run_label(next_run_at: Option<&str>, now_ms: u64) -> String {
    let Some(value) = next_run_at else {
        return "\u{2014}".to_string();
    };
    let Some(at) = crate::agents_view_state::iso_to_unix_ms(value) else {
        return value.to_string();
    };
    let delta = ((at - now_ms as i64).max(0) as f64) / 1000.0;
    let seconds = (delta.round() as i64).max(1);
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = ((seconds as f64) / 60.0).round() as i64;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = ((minutes as f64) / 60.0).round() as i64;
    if hours < 24 {
        return format!("{hours}h");
    }
    let days = ((hours as f64) / 24.0).round() as i64;
    format!("{days}d")
}
