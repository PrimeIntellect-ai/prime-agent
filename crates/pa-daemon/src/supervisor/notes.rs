use super::{paths, util, Arc, Result, Supervisor, Value};

const DAEMON_EVENT_SUMMARY_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);

pub(crate) struct DaemonEventCounts {
    window_started: std::time::Instant,
    counts: std::collections::BTreeMap<String, u64>,
    saved_sessions_usage_rows_max: u64,
}

impl Default for DaemonEventCounts {
    fn default() -> Self {
        Self {
            window_started: std::time::Instant::now(),
            counts: std::collections::BTreeMap::new(),
            saved_sessions_usage_rows_max: 0,
        }
    }
}

fn send_daemon_event_summary(client: &pa_telemetry::TelemetryClient, counts: &DaemonEventCounts) {
    pa_core::session_engine::telemetry::track_daemon_event_summary(
        client,
        counts.window_started.elapsed().as_millis() as u64,
        &counts.counts,
        counts.saved_sessions_usage_rows_max,
    );
}

impl Supervisor {
    fn telemetry_recording_on(&self) -> bool {
        let cwd = std::env::current_dir().unwrap_or_default();
        let switch = pa_core::session_engine::telemetry::telemetry_enabled_switch(
            &cwd,
            &self.options.agent_dir,
        );
        (switch.enabled)()
    }

    pub(crate) fn note_children_closed(&self, count: usize) {
        if count == 0 {
            return;
        }
        if !self.telemetry_recording_on() {
            return;
        }
        if let Some(client) = &*self.telemetry.lock().unwrap() {
            pa_core::session_engine::telemetry::track_worker_children_closed(client, count);
        }
    }

    pub(super) fn note_catalog_refresh(&self, count: usize) {
        if !self.telemetry_recording_on() {
            return;
        }
        if let Some(client) = &*self.telemetry.lock().unwrap() {
            pa_core::session_engine::telemetry::track_catalog_refresh(client, count);
        }
    }

    pub(crate) fn note_daemon_event(&self, kind: &str, exit_reason: Option<&str>) {
        let key = match (kind, exit_reason) {
            ("worker_exited", Some("normal")) => "worker_exited_normal_count".to_string(),
            ("worker_exited", _) => "worker_exited_crash_count".to_string(),
            (kind, _) => format!("{kind}_count"),
        };
        self.count_daemon_event(|counts| *counts.counts.entry(key).or_default() += 1);
    }

    pub(crate) fn note_saved_sessions_listed(&self, rows_with_usage: usize) {
        self.count_daemon_event(|counts| {
            *counts
                .counts
                .entry("saved_sessions_list_count".to_string())
                .or_default() += 1;
            counts.saved_sessions_usage_rows_max = counts
                .saved_sessions_usage_rows_max
                .max(rows_with_usage as u64);
        });
    }

    fn count_daemon_event(&self, update: impl FnOnce(&mut DaemonEventCounts)) {
        if !self.telemetry_recording_on() {
            return;
        }
        let Some(client) = self.telemetry.lock().unwrap().clone() else {
            return;
        };
        let mut counts = self
            .daemon_event_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        update(&mut counts);
        if counts.window_started.elapsed() >= DAEMON_EVENT_SUMMARY_WINDOW {
            send_daemon_event_summary(&client, &std::mem::take(&mut *counts));
        }
    }

    pub(super) async fn flush_telemetry_on_exit(&self) {
        let Some(client) = self.telemetry.lock().unwrap().take() else {
            return;
        };
        let counts = std::mem::take(
            &mut *self
                .daemon_event_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !counts.counts.is_empty() {
            send_daemon_event_summary(&client, &counts);
        }
        let _ = client.shutdown().await;
    }

    pub(crate) fn publish_session_event(&self, active_session_id: &str, payload: &Arc<Value>) {
        let outcome = self.session_subscribers.publish(active_session_id, payload);
        if !outcome.lagged.is_empty() {
            self.log_line(&format!(
                "clients {} lagged on the session event queue: frames dropped (session {active_session_id})",
                outcome.lagged.join(", ")
            ));
        }
    }

    pub(crate) fn note_compaction_abort_declared(&self) {
        if !self.telemetry_recording_on() {
            return;
        }
        if let Some(client) = &*self.telemetry.lock().unwrap() {
            pa_core::session_engine::telemetry::track_compaction_abort_declared(client);
        }
    }

    pub(crate) fn log_line(&self, message: &str) {
        self.log.append(&format!("[{}] {message}", util::now_iso()));
    }

    pub(crate) async fn rlm_spawn_ledger_for(
        self: &Arc<Self>,
        session_dir: Option<&str>,
    ) -> Result<std::sync::Arc<crate::rlm_ledger::RlmSpawnLedger>> {
        let default_dir = paths::sessions_dir(&self.options.agent_dir)?;
        let requested = match session_dir {
            Some(dir) => paths::expand_tilde(dir)?,
            None => default_dir.clone(),
        };
        if requested != default_dir {
            let log = paths::RotatingLog::new(paths::daemon_log_path(
                &self.options.socket_path,
                &self.options.agent_dir,
            ));
            return Ok(std::sync::Arc::new(crate::rlm_ledger::RlmSpawnLedger::new(
                &self.options.agent_dir,
                &requested,
                move |message| {
                    log.append(&format!("[{}] {message}", util::now_iso()));
                },
            )));
        }
        let mut cached = self.rlm_ledger.lock().await;
        if let Some(ledger) = cached.as_ref() {
            return Ok(std::sync::Arc::clone(ledger));
        }
        let log = paths::RotatingLog::new(paths::daemon_log_path(
            &self.options.socket_path,
            &self.options.agent_dir,
        ));
        let ledger = std::sync::Arc::new(crate::rlm_ledger::RlmSpawnLedger::new(
            &self.options.agent_dir,
            &requested,
            move |message| {
                log.append(&format!("[{}] {message}", util::now_iso()));
            },
        ));
        *cached = Some(std::sync::Arc::clone(&ledger));
        Ok(ledger)
    }
}
