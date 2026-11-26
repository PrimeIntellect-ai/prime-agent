//! The `factory_activity` worker arm: the `/factory` view's daemon lane.

//! One session-addressed command reaches this session's kernel factory
//! executor (the bridge registered by the pa-core session engine): the
//! payload's `action` rides the out-of-band kernel frame, and the kernel's
//! reply returns verbatim (the run registry stays kernel-owned); the
//! unscoped graph also carries the session's stored spec count. The
//! `run` action's model preflight (the allowlist pin, request auth)
//! happens in the session engine before the frame — a doomed run fails
//! before any child spawns.

use std::path::Path;

use serde_json::{json, Value};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

/// The `factory_activity` capability's advertisement gate: the factory is
/// opt-in (`factory.enabled` in the shared settings file, default off),
/// so a disabled factory never surfaces its lane — no capability, no
/// dock group, no page. Both hello surfaces (the supervisor's and the
/// worker's) advertise the lane only while the setting reads enabled.
pub(crate) fn factory_lane_enabled(agent_dir: &Path) -> bool {
    pa_core::settings::SettingsManager::create(
        std::env::current_dir().unwrap_or_default(),
        agent_dir,
    )
    .get_factory_enabled()
}

/// A session's own stored factory specs: the factory entries of its local harness store, read
/// from disk without a kernel. The global store and the runtime's shared library machines are
/// every session's, so they never count.
pub(crate) fn stored_factory_spec_count(session_artifact_dir: &Path) -> usize {
    pa_core::refinement::get_local_harness_state_dir(Some(session_artifact_dir)).map_or(0, |dir| {
        pa_core::refinement::load_harness_state(&dir, pa_core::refinement::HarnessScope::Local)
            .entries[&pa_core::refinement::RefinementKind::Factory]
            .len()
    })
}

/// The executor's run-registry directory under a session's artifact dir
/// (`RUNS_DIR_NAME` in `prime-agent-runtime/src/rlm/factory.py`): one
/// `<run id>.json` per durable run, retired when the run goes terminal,
/// so the archive on disk holds only runs that are not finished.
pub(crate) const FACTORY_RUNS_DIR_NAME: &str = "factory-runs";

/// How long a durable run record still counts as an active run: the
/// executor retires a record when its run goes terminal, but a record
/// nothing has written for this long belongs to a run no live kernel
/// drives (a frozen or abandoned run), so it stops counting before it
/// can hold an idle session busy forever.
pub(crate) const FACTORY_SAVED_RECORD_RETENTION: std::time::Duration =
    std::time::Duration::from_hours(24);

/// The session's durable factory run records that still count as active:
/// the records under [`FACTORY_RUNS_DIR_NAME`] younger than
/// [`FACTORY_SAVED_RECORD_RETENTION`]. A record whose mtime reads in the
/// future (clock skew) counts as fresh.
pub(crate) fn live_factory_run_count(session_artifact_dir: &Path) -> usize {
    let runs_dir = session_artifact_dir.join(FACTORY_RUNS_DIR_NAME);
    let Ok(entries) = std::fs::read_dir(&runs_dir) else {
        return 0;
    };
    entries.flatten().filter(is_live_run_record).count()
}

/// Whether one directory entry is a run record the retention window still
/// covers: a `.json` file (staging temporaries and the tombstone ledger
/// never count) whose modification time is not older than the window. An
/// unreadable record does not count; a future mtime (clock skew) does.
fn is_live_run_record(entry: &std::fs::DirEntry) -> bool {
    let path = entry.path();
    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
        return false;
    }
    let Ok(modified) = std::fs::metadata(&path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    match modified.elapsed() {
        Ok(age) => age <= FACTORY_SAVED_RECORD_RETENTION,
        Err(_) => true,
    }
}

/// The capabilities a hello advertises: the default set, minus the
/// `factory_activity` lane while the factory stays disabled (the opt-in
/// gate; the settings read is fresh per connection, so a `/factory on`
/// toggle surfaces on the next client start).
pub(crate) fn advertised_server_capabilities(agent_dir: &Path) -> Vec<String> {
    let mut capabilities = crate::protocol::default_server_capabilities();
    if !factory_lane_enabled(agent_dir) {
        capabilities.retain(|capability| capability != "factory_activity");
    }
    capabilities
}

impl Worker {
    /// `factory_activity`: one factory action over this session's kernel.
    /// The arm mirrors `handle_kernel_bash_activity`: the engine owns the
    /// kernel scope, and a missing session answers with the same "Kernel
    /// is not running" refusal — except the unscoped graph, which still
    /// answers the session's stored specs.
    pub(crate) async fn handle_factory_activity(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("factory_activity") {
            return response;
        }
        let action = payload
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if action.is_empty() {
            return response_failure(None, "factory_activity", "action is required", None);
        }
        let run_id = payload
            .get("runId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let spec_id = payload
            .get("specId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let timeout_ms = payload.get("timeoutMs").and_then(Value::as_u64);
        // The machines page's list reads the library from disk (the one Rust
        // scan): no kernel, no core session. The kernel's factory gate never
        // sees this read, so it refuses here while the factory is disabled;
        // the settings read and the scan both stay off the executor.
        if action == "library" && spec_id.is_none() {
            let agent_dir = self.config.agent_dir.clone();
            let listed = tokio::task::spawn_blocking(move || {
                factory_lane_enabled(&agent_dir).then(|| {
                    pa_core::session_engine::factory_host::machine_library(&agent_dir).to_json()
                })
            })
            .await;
            return match listed {
                Ok(Some(listed)) => response_success(None, "factory_activity", Some(listed)),
                Ok(None) => response_failure(
                    None,
                    "factory_activity",
                    pa_core::refinement::FACTORY_DISABLED_MESSAGE,
                    None,
                ),
                Err(error) => response_failure(
                    None,
                    "factory_activity",
                    &format!("machine library scan failed: {error}"),
                    None,
                ),
            };
        }
        let reply = match &self.agent_engine {
            Some(engine) => {
                engine
                    .factory_activity(
                        &action,
                        run_id.as_deref(),
                        spec_id.as_deref(),
                        timeout_ms,
                        payload.get("entry"),
                        payload.get("instance"),
                    )
                    .await
            }
            None => Err(anyhow::anyhow!(
                pa_types::daemon::KERNEL_NOT_RUNNING_MESSAGE
            )),
        };
        // The unscoped graph (the dock's and the agents view's poll) and
        // the overview's arming-free peek both list runs: a live session
        // without a kernel (not booted yet, or passivated) answers them
        // with no runs instead of the refusal.
        let lists_runs =
            matches!(action.as_str(), "graph" | "peek") && run_id.is_none() && spec_id.is_none();
        let reply = match reply {
            Err(error)
                if lists_runs
                    && error.to_string() == pa_types::daemon::KERNEL_NOT_RUNNING_MESSAGE =>
            {
                Ok(json!({ "runs": [] }))
            }
            reply => reply,
        };
        match reply {
            Ok(mut result) => {
                // The graph (the dock's and the agents view's poll) also
                // carries the session's stored specs: durable harness entries.
                if action == "graph" && run_id.is_none() && spec_id.is_none() {
                    match self.stored_factory_specs().await {
                        Ok(count) => result["factorySpecs"] = json!(count),
                        Err(error) => {
                            return response_failure(
                                None,
                                "factory_activity",
                                &format!("{error:#}"),
                                None,
                            )
                        }
                    }
                }
                response_success(None, "factory_activity", Some(result))
            }
            Err(error) => response_failure(None, "factory_activity", &format!("{error:#}"), None),
        }
    }

    /// This session's stored factory specs; an in-memory session has none.
    async fn stored_factory_specs(&self) -> anyhow::Result<usize> {
        let artifacts = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.store.as_ref().and_then(|store| {
                crate::scheduled_jobs::session_artifact_dir(&store.path, store.session_id())
            })
        };
        // Harness files may live on slow storage. Keep reads and JSON parsing
        // off the async executor used by the worker's dispatch loop.
        tokio::task::spawn_blocking(move || {
            artifacts.as_deref().map_or(0, stored_factory_spec_count)
        })
        .await
        .map_err(|error| anyhow::anyhow!("factory spec reader failed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A live session without a kernel (not booted yet, or passivated) still answers the unscoped
    /// graph: no runs, and its own stored specs from its local harness store — never the global
    /// store's.
    #[tokio::test]
    async fn a_live_session_without_a_kernel_answers_its_stored_specs() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions dir");
        let agent_dir = dir.path().join("agent");
        let worker = Worker::new(
            crate::worker::WorkerConfig {
                socket_path: dir.path().join("worker.sock"),
                supervisor_socket_path: std::path::PathBuf::new(),
                token: "token".to_string(),
                worker_instance_id: String::new(),
                active_session_id: "no-kernel".to_string(),
                agent_dir: agent_dir.clone(),
                recovery_journal_path: dir.path().join("recovery.jsonl"),
                telemetry_disabled: Some(true),
                script: Some(serde_json::json!({ "responses": [] })),
            },
            None,
        );
        let created = worker
            .dispatch(
                "create",
                &serde_json::json!({ "cwd": "/tmp", "sessionDir": sessions }),
            )
            .await;
        assert!(created.success, "{created:?}");
        let artifacts = {
            let core = worker.core.lock().unwrap();
            let store = core.store.as_ref().expect("persisted session");
            crate::scheduled_jobs::session_artifact_dir(&store.path, store.session_id())
        };
        crate::test_support::write_factory_specs(
            &pa_core::refinement::get_local_harness_state_dir(artifacts.as_deref())
                .expect("local harness dir"),
            &["a", "b"],
        );
        crate::test_support::write_factory_specs(
            &pa_core::refinement::get_global_harness_state_dir(&agent_dir),
            &["shared"],
        );
        let graph = worker
            .dispatch(
                "factory_activity",
                &serde_json::json!({ "action": "graph" }),
            )
            .await;
        assert!(graph.success, "{graph:?}");
        assert_eq!(
            graph.data,
            Some(serde_json::json!({ "runs": [], "factorySpecs": 2 }))
        );
        #[cfg(unix)]
        {
            let harness = pa_core::refinement::get_local_harness_state_dir(artifacts.as_deref())
                .expect("local harness dir");
            let state_path = pa_core::refinement::get_harness_state_path(&harness);
            let payload = serde_json::json!({ "action": "graph" });
            let slow_graph = crate::test_support::assert_async_file_read(
                &state_path,
                worker.dispatch("factory_activity", &payload),
            )
            .await;
            assert_eq!(
                slow_graph.data,
                Some(serde_json::json!({ "runs": [], "factorySpecs": 2 }))
            );
        }
        let _ = worker.dispatch("kill", &serde_json::json!({})).await;
    }

    /// The machines page's list reads the library from disk: a session with
    /// no kernel lists the user level's machine with its source, and the list
    /// refuses while the factory is disabled.
    #[tokio::test]
    async fn the_library_list_answers_without_a_kernel() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions dir");
        let agent_dir = dir.path().join("agent");
        let machine = agent_dir.join("machines/list-probe");
        std::fs::create_dir_all(machine.join("prompts")).expect("machine dir");
        std::fs::write(
            machine.join("machine.toml"),
            "format = 1\nname = \"list-probe\"\nversion = 1\ndescription = \"Probe.\"\n\n[states.go]\nentry = true\nagent = { prompt = \"prompts/go.md\" }\n",
        )
        .expect("machine.toml");
        std::fs::write(machine.join("prompts/go.md"), "Go.\n").expect("prompt");
        let worker = Worker::new(
            crate::worker::WorkerConfig {
                socket_path: dir.path().join("worker.sock"),
                supervisor_socket_path: std::path::PathBuf::new(),
                token: "token".to_string(),
                worker_instance_id: String::new(),
                active_session_id: "library-list".to_string(),
                agent_dir: agent_dir.clone(),
                recovery_journal_path: dir.path().join("recovery.jsonl"),
                telemetry_disabled: Some(true),
                script: Some(serde_json::json!({ "responses": [] })),
            },
            None,
        );
        let created = worker
            .dispatch(
                "create",
                &serde_json::json!({ "cwd": "/tmp", "sessionDir": sessions }),
            )
            .await;
        assert!(created.success, "{created:?}");
        let payload = serde_json::json!({ "action": "library" });
        let list = || worker.dispatch("factory_activity", &payload);
        // The factory is off by default: the list refuses like the kernel.
        let refused = list().await;
        assert_eq!(
            refused.error.as_deref(),
            Some(pa_core::refinement::FACTORY_DISABLED_MESSAGE),
            "{refused:?}"
        );
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"factory": {"enabled": true}}"#,
        )
        .expect("write settings");
        let listed = list().await;
        assert!(listed.success, "{listed:?}");
        let data = listed.data.expect("list data");
        let row = data["machines"]
            .as_array()
            .expect("machines")
            .iter()
            .find(|row| row["name"] == "list-probe")
            .expect("the user machine is listed");
        assert_eq!(
            (&row["source"], &row["kind"], &row["description"]),
            (
                &serde_json::json!("user"),
                &serde_json::json!("directory"),
                &serde_json::json!("Probe.")
            )
        );
        let _ = worker.dispatch("kill", &serde_json::json!({})).await;
    }

    /// The opt-in default: no settings file, no factory lane.
    #[test]
    fn the_factory_lane_stays_unadvertised_until_enabled() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");

        let disabled = advertised_server_capabilities(&agent_dir);
        assert!(
            !disabled
                .iter()
                .any(|capability| capability == "factory_activity"),
            "the default factory gate stays off: {disabled:?}"
        );

        // `/factory on` persists `factory.enabled` in the settings file —
        // the exact shared key the lane advertisement reads.
        let settings = serde_json::json!({ "factory": { "enabled": true } });
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::to_string(&settings).expect("serialize"),
        )
        .expect("write settings");
        let enabled = advertised_server_capabilities(&agent_dir);
        assert!(
            enabled
                .iter()
                .any(|capability| capability == "factory_activity"),
            "the enabled factory advertises its lane: {enabled:?}"
        );

        // `/factory off` re-reads as disabled: the lane leaves the
        // advertisement again.
        let off = serde_json::json!({ "factory": { "enabled": false } });
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::to_string(&off).expect("serialize"),
        )
        .expect("write settings");
        let disabled_again = advertised_server_capabilities(&agent_dir);
        assert!(
            !disabled_again
                .iter()
                .any(|capability| capability == "factory_activity"),
            "the disabled factory lane leaves the advertisement: {disabled_again:?}"
        );
    }

    /// One run record under the session's artifact dir, with its
    /// modification time pinned.
    fn write_record(runs: &Path, name: &str, at: std::time::SystemTime) {
        let path = runs.join(name);
        std::fs::write(&path, "{}").expect("write record");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open record")
            .set_modified(at)
            .expect("set mtime");
    }

    /// The archive holds only runs that are not finished, so a record
    /// counts as an active run until the executor retires it — and a
    /// record no live kernel has written for the retention window stops
    /// counting, so an abandoned one cannot hold a session busy forever.
    #[test]
    fn live_run_records_count_until_retirement() {
        let dir = tempfile::tempdir().expect("temp dir");
        let artifacts = dir.path().join("session-artifacts").join("s1");
        // No runs directory: no runs, never an error.
        assert_eq!(live_factory_run_count(&artifacts), 0);
        let runs = artifacts.join(FACTORY_RUNS_DIR_NAME);
        std::fs::create_dir_all(&runs).expect("runs dir");
        let now = std::time::SystemTime::now();
        let stale = now
            .checked_sub(
                FACTORY_SAVED_RECORD_RETENTION
                    .checked_add(std::time::Duration::from_secs(1))
                    .expect("retention plus margin"),
            )
            .expect("stale time");
        write_record(&runs, "run-live.json", now);
        write_record(&runs, "run-old.json", stale);
        write_record(&runs, ".run-staging.json.tmp", now);
        std::fs::write(runs.join("retired.jsonl"), "\n").expect("tombstones");
        assert_eq!(live_factory_run_count(&artifacts), 1);
        // The executor retires a terminal run's record: an empty archive
        // counts nothing.
        std::fs::remove_file(runs.join("run-live.json")).expect("retire the live record");
        assert_eq!(live_factory_run_count(&artifacts), 0);
    }
}
