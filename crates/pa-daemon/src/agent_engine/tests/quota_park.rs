//! The quota-park tests (the park entry/wake durability, resume/retire clearing).
use super::*;

/// An engine with the quota-park seams live (cron wiring, supervisor link, durable session id).
fn park_engine(dir: &std::path::Path) -> AgentSessionEngine {
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    let session_file = dir.join("session.jsonl");
    std::fs::write(
        &session_file,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session",
                "version": 3,
                "id": "park-session",
                "timestamp": "2026-01-01T00:00:00.000Z",
                "cwd": dir.display().to_string(),
            })
        ),
    )
    .unwrap();
    let store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    store.register_session_artifact("park-session", &dir.join("artifacts"));
    let cron_store = pa_core::session_engine::runtime_wiring::KernelCronWiring {
        store: std::sync::Arc::clone(&store),
        binding: None,
        mutation_hook: None,
    };
    AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.to_path_buf(),
        agent_dir: dir.join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: Some(session_file),
        faux_script: None,
        supervisor_link: Some(SupervisorLinkConfig {
            socket_path: dir.join("supervisor.sock"),
            active_session_id: "active-park".to_string(),
            worker_token: "token".to_string(),
        }),
        telemetry_disabled: None,
        cron_store: Some(cron_store),
        queued_steering_probe: None,
    })
    .unwrap()
}

fn quota_failure_message(
    kind: Option<&str>,
    retry_after_ms: Option<u64>,
) -> pa_agent::types::AssistantMessage {
    let details = serde_json::json!({
        "kind": kind,
        "retryAfterMs": retry_after_ms,
    });
    pa_agent::types::AssistantMessage {
        content: vec![],
        api: "openai-completions".to_string(),
        provider: "battery".to_string(),
        model: "mock-1".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: Some(vec![pa_agent::types::AssistantMessageDiagnostic {
            kind: "provider_stream_failure".to_string(),
            timestamp: 0,
            error: None,
            details: Some(details),
        }]),
        usage: pa_agent::types::Usage::zero(),
        stop_reason: pa_agent::types::StopReason::Error,
        stop_reason_raw: None,
        error_message: Some("You have hit your usage limit".to_string()),
        timestamp: 0,
    }
}

/// The park entry appender's write-failure propagation: a PERSISTING
/// manager whose file becomes a directory fails the append (EISDIR, root
/// included) and the `io::Result` reaches the caller.
#[tokio::test]
async fn a_failed_park_entry_write_propagates_to_the_caller() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let session_file = dir.path().join("session.jsonl");
    // A persisting manager over the session file.
    let handle = std::sync::Arc::new(tokio::sync::Mutex::new(
        pa_core::session::manager::SessionManager::open(dir.path(), dir.path(), &session_file),
    ));
    // Seed the first assistant entry: custom appends before it defer
    // (the pre-first-assistant buffer, TS parity).
    handle
        .lock()
        .await
        .append_message(pa_types::session::AgentMessage::Assistant(
            pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: "seed".to_string(),
                        text_signature: None,
                        rest: Map::default(),
                    },
                )],
                api: "faux".to_string(),
                provider: "faux".to_string(),
                model: "faux-1".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 2,
                rest: Map::default(),
            },
        ))
        .expect("the assistant seed persists");
    // Break the durable write: the session file becomes a directory.
    std::fs::remove_file(&session_file).expect("remove the session file");
    std::fs::create_dir(&session_file).expect("block the session file path");
    let result = engine
        .append_quota_park_entry(
            Some(handle),
            crate::util::now_ms() + 30_000,
            1,
            Some("job-1"),
            Some("battery"),
        )
        .await;
    assert!(
        result.is_err(),
        "a failed durable write must propagate to the park-arming gate"
    );
}

#[tokio::test]
async fn quota_failure_beyond_cap_parks_with_a_durable_wake() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let message = quota_failure_message(Some("rate_limit"), Some(3_600_000));
    // Captured BEFORE the park call: test-process delay can only widen
    // the slack, never shrink it under the window's lower bound.
    let before_park_ms = crate::util::now_ms();
    let outcome = engine
            .park_for_quota_reset(
                &message,
                "Provider requested a 3600s wait before retrying (above retry.provider.maxRetryDelayMs=60000ms)",
            )
            .await
            .expect("the park fires");
    assert!(
        outcome.status_message.contains("Session parked until ")
            && outcome.status_message.contains(
                "and will resume automatically (retry.provider.waitForUsage.pauseUntilReset)"
            )
    );
    assert!(engine.is_quota_parked());
    let park = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("parked");
    assert_eq!(park.park_count, 1);
    let job_id = park.job_id.expect("the wake job id");
    let store = engine.config.cron_store.as_ref().expect("wiring").clone();
    let job = store
        .store
        .list()
        .into_iter()
        .find(|job| job.id == job_id)
        .expect("the durable wake job");
    assert_eq!(
        job.label.as_deref(),
        Some("quota-resume"),
        "the wake carries the quota-resume label"
    );
    assert_eq!(
        job.prompt,
        pa_core::session_engine::provider_park::QUOTA_RESUME_MARKER_TEXT
    );
    assert_eq!(job.schedule.kind, pa_core::cron::ScheduleKind::Once);
    assert_eq!(job.active_session_id, "active-park");
    assert_eq!(job.session_id, "park-session");
    // The wake sits ~30s past the reported reset (the grace).
    let resume_slack = park.resume_at_ms as i64 - (before_park_ms as i64 + 3_600_000);
    assert!(
        (25_000..=40_000).contains(&resume_slack),
        "resume slack {resume_slack}"
    );
}

#[tokio::test]
async fn repeat_failure_while_parked_keeps_the_scheduled_wake() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let message = quota_failure_message(Some("rate_limit"), Some(3_600_000));
    let first = engine
        .park_for_quota_reset(&message, "abort sentence")
        .await
        .expect("the first park fires");
    assert!(first.status_message.contains("Session parked until"));
    let before = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("parked");
    let second = engine
        .park_for_quota_reset(&message, "abort sentence")
        .await
        .expect("the already-parked arm surfaces");
    assert!(
        second
            .status_message
            .starts_with("Session is parked until ")
            && second
                .status_message
                .contains("this turn ended without a retry"),
        "the already-parked wording surfaces: {second:?}"
    );
    let after = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("still parked");
    assert_eq!(before.job_id, after.job_id, "the wake is not rescheduled");
    assert_eq!(after.park_count, 1, "the repeat consumes no park");
    let store = engine.config.cron_store.as_ref().expect("wiring").clone();
    assert_eq!(store.store.list().len(), 1, "no second wake job is created");
}

/// Non-quota failures never park; a quota failure without a reported reset keeps the abort.
#[tokio::test]
async fn non_quota_and_no_reset_failures_do_not_park() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let non_quota = quota_failure_message(Some("server_error"), Some(3_600_000));
    assert!(engine
        .park_for_quota_reset(&non_quota, "abort")
        .await
        .is_none());
    let no_reset = quota_failure_message(Some("rate_limit"), None);
    assert!(engine
        .park_for_quota_reset(&no_reset, "abort")
        .await
        .is_none());
    assert!(!engine.is_quota_parked());
}

#[tokio::test]
async fn spent_park_budget_clears_the_stale_park() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    // Arm a wake, then age the park state past its wake time: the
    // budget check runs against a wake that already fired.
    let fired_job_id = engine
        .create_quota_resume_job(crate::util::now_ms() + 60_000)
        .await
        .expect("wake job");
    *engine.quota_park.lock().expect("park state") = Some(QuotaParkState {
        park_count: engine.park_policy().max_parks,
        resume_at_ms: crate::util::now_ms() - 60_000,
        job_id: Some(fired_job_id),
        wake_retries: 0,
    });
    let message = quota_failure_message(Some("rate_limit"), Some(3_600_000));
    assert!(
        engine
            .park_for_quota_reset(&message, "abort")
            .await
            .is_none(),
        "the spent budget declines the park"
    );
    assert!(
        !engine.is_quota_parked(),
        "the stale park clears when the episode ends"
    );
}

#[tokio::test]
async fn consumed_wake_without_reset_re_arms_bounded() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let fired_job_id = engine
        .create_quota_resume_job(crate::util::now_ms() + 60_000)
        .await
        .expect("wake job");
    *engine.quota_park.lock().expect("park state") = Some(QuotaParkState {
        park_count: 1,
        resume_at_ms: crate::util::now_ms() - 60_000,
        job_id: Some(fired_job_id),
        wake_retries: 0,
    });
    let no_reset = quota_failure_message(Some("rate_limit"), None);
    let outcome = engine
        .park_for_quota_reset(&no_reset, "abort")
        .await
        .expect("the re-arm fires");
    assert!(outcome
        .status_message
        .starts_with("Session is parked until "));
    let park = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("re-armed");
    assert_eq!(park.park_count, 1, "the re-arm consumes no park");
    assert_eq!(park.wake_retries, 1);
    let store = engine.config.cron_store.as_ref().expect("wiring").clone();
    assert_eq!(
        store.store.list().len(),
        2,
        "the re-arm creates a replacement wake"
    );
    // Spend the re-arm budget: the park drops and the give-up stands.
    *engine.quota_park.lock().expect("park state") = Some(QuotaParkState {
        park_count: park.park_count,
        resume_at_ms: crate::util::now_ms() - 60_000,
        job_id: park.job_id,
        wake_retries: QUOTA_WAKE_MAX_RETRIES,
    });
    assert!(
        engine
            .park_for_quota_reset(&no_reset, "abort")
            .await
            .is_none(),
        "the spent re-arm budget drops the park"
    );
    assert!(!engine.is_quota_parked());
}

/// The replacement teardown ends the retired session's park with it,
/// so an unparked replacement is never reported quota-parked.
#[tokio::test]
async fn retire_session_runtime_clears_the_live_park() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let message = quota_failure_message(Some("rate_limit"), Some(3_600_000));
    engine
        .park_for_quota_reset(&message, "abort")
        .await
        .expect("the park fires");
    assert!(engine.is_quota_parked());
    engine.retire_session_runtime().await;
    assert!(
        !engine.is_quota_parked(),
        "the retired session's park ends with it"
    );
}

/// A parked session that completes a model call resumes; an early success
/// queues the marker.
#[tokio::test]
async fn early_resume_clears_the_park_and_cancels_the_wake() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let message = quota_failure_message(Some("rate_limit"), Some(3_600_000));
    engine
        .park_for_quota_reset(&message, "abort")
        .await
        .expect("the park fires");
    let job_id = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("parked")
        .job_id
        .expect("wake");
    let store = engine.config.cron_store.as_ref().expect("wiring").clone();
    assert_eq!(store.store.list().len(), 1);
    engine.resume_quota_park(false).await;
    assert!(!engine.is_quota_parked(), "the park clears on resume");
    let job = store
        .store
        .list()
        .into_iter()
        .find(|job| job.id == job_id)
        .expect("the wake job still exists");
    assert_eq!(
        job.status,
        pa_core::cron::JobStatus::Cancelled,
        "the pending wake cancels on resume"
    );
}

fn reopen_park_engine(
    dir: &std::path::Path,
    store: &std::sync::Arc<pa_core::cron::store::AgentCronJobStore>,
) -> AgentSessionEngine {
    let cron_store = pa_core::session_engine::runtime_wiring::KernelCronWiring {
        store: std::sync::Arc::clone(store),
        binding: None,
        mutation_hook: None,
    };
    AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.to_path_buf(),
        agent_dir: dir.join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: Some(dir.join("session.jsonl")),
        faux_script: Some(
            serde_json::json!({ "engine": "faux", "responses": [{ "text": "ok" }] }).to_string(),
        ),
        supervisor_link: Some(SupervisorLinkConfig {
            socket_path: dir.join("supervisor.sock"),
            active_session_id: "active-park".to_string(),
            worker_token: "token".to_string(),
        }),
        telemetry_disabled: Some(true),
        cron_store: Some(cron_store),
        queued_steering_probe: None,
    })
    .unwrap()
}

fn write_pause_until_reset(dir: &std::path::Path, enabled: bool) {
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "retry": {
                "provider": {
                    "waitForUsage": {
                        "pauseUntilReset": enabled,
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn init_park_session_file(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    let session_file = dir.join("session.jsonl");
    std::fs::write(
        &session_file,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session",
                "version": 3,
                "id": "park-session",
                "timestamp": "2026-01-01T00:00:00.000Z",
                "cwd": dir.display().to_string(),
            })
        ),
    )
    .unwrap();
    session_file
}

fn seed_persisted_quota_park(dir: &std::path::Path, resume_at_ms: u64, job_id: Option<&str>) {
    let session_file = if dir.join("session.jsonl").exists() {
        dir.join("session.jsonl")
    } else {
        init_park_session_file(dir)
    };
    let mut manager = pa_core::session::manager::SessionManager::open(dir, dir, &session_file);
    manager
        .append_message(pa_types::session::AgentMessage::Assistant(
            pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: "seed".to_string(),
                        text_signature: None,
                        rest: Map::default(),
                    },
                )],
                api: "faux".to_string(),
                provider: "faux".to_string(),
                model: "faux-1".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 2,
                rest: Map::default(),
            },
        ))
        .expect("seed assistant entry");
    manager
        .append_custom_entry(
            pa_core::session_engine::provider_park::PROVIDER_QUOTA_PARK_ENTRY,
            Some(serde_json::json!({
                "resumeAt": pa_core::session::manager::format_iso(resume_at_ms as i64),
                "parkCount": 1,
                "jobId": job_id,
                "provider": "battery",
            })),
        )
        .expect("seed quota park entry");
}

#[tokio::test]
async fn reopen_with_pause_until_reset_false_cancels_active_wake_and_clears_park() {
    let dir = tempfile::TempDir::new().unwrap();
    let store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    store.register_session_artifact("park-session", &dir.path().join("artifacts"));
    init_park_session_file(dir.path());
    let resume_at_ms = crate::util::now_ms() + 3_600_000;
    let seeder = reopen_park_engine(dir.path(), &store);
    let active_job_id = seeder
        .create_quota_resume_job(resume_at_ms)
        .await
        .expect("seed wake job");
    seed_persisted_quota_park(dir.path(), resume_at_ms, Some(&active_job_id));
    write_pause_until_reset(dir.path(), false);

    let engine = reopen_park_engine(dir.path(), &store);
    let model = engine.resolve_model().expect("faux model");
    engine
        .ensure_core_session_async(&model)
        .await
        .expect("reopen session");

    assert!(
        !engine.is_quota_parked(),
        "pauseUntilReset=false must not restore a persisted quota park"
    );
    let jobs = store.list();
    assert_eq!(jobs.len(), 1, "no replacement wake job should be created");
    assert_eq!(
        jobs[0].status,
        pa_core::cron::JobStatus::Cancelled,
        "pending quota-resume wake job must be cancelled on opt-out reopen"
    );
    let persistence = engine
        .session
        .lock()
        .await
        .as_ref()
        .expect("built session")
        .session
        .shared_persistence();
    assert!(
        persistence.lock().await.latest_quota_park().is_none(),
        "cleared park must record a resume entry so re-enabling does not resurrect it"
    );
    engine.dispose_kernel().await;
}

#[tokio::test]
async fn reopen_with_pause_until_reset_false_does_not_recreate_missing_wake_job() {
    let dir = tempfile::TempDir::new().unwrap();
    let store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    store.register_session_artifact("park-session", &dir.path().join("artifacts"));
    let resume_at_ms = crate::util::now_ms() + 3_600_000;
    seed_persisted_quota_park(dir.path(), resume_at_ms, Some("missing-wake-job"));
    write_pause_until_reset(dir.path(), false);

    let engine = reopen_park_engine(dir.path(), &store);
    let model = engine.resolve_model().expect("faux model");
    engine
        .ensure_core_session_async(&model)
        .await
        .expect("reopen session");

    assert!(
        !engine.is_quota_parked(),
        "pauseUntilReset=false must not restore a persisted quota park"
    );
    assert!(
        store.list().is_empty(),
        "pauseUntilReset=false must not create a new quota-resume wake job"
    );
    let persistence = engine
        .session
        .lock()
        .await
        .as_ref()
        .expect("built session")
        .session
        .shared_persistence();
    assert!(persistence.lock().await.latest_quota_park().is_none());
    engine.dispose_kernel().await;
}

#[tokio::test]
async fn reopen_with_pause_until_reset_false_leaves_completed_wake_intact() {
    let dir = tempfile::TempDir::new().unwrap();
    let store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    store.register_session_artifact("park-session", &dir.path().join("artifacts"));
    init_park_session_file(dir.path());
    let resume_at_ms = crate::util::now_ms() + 3_600_000;
    let seeder = reopen_park_engine(dir.path(), &store);
    let completed_job_id = seeder
        .create_quota_resume_job(resume_at_ms)
        .await
        .expect("seed wake job");
    store
        .record_run_result(
            &completed_job_id,
            &pa_core::cron::store::RecordRunOptions {
                error: None,
                now: Some(crate::util::now_ms()),
            },
        )
        .expect("mark job completed");
    seed_persisted_quota_park(dir.path(), resume_at_ms, Some(&completed_job_id));
    write_pause_until_reset(dir.path(), false);

    let engine = reopen_park_engine(dir.path(), &store);
    let model = engine.resolve_model().expect("faux model");
    engine
        .ensure_core_session_async(&model)
        .await
        .expect("reopen session");

    assert!(!engine.is_quota_parked());
    let jobs = store.list();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0].status,
        pa_core::cron::JobStatus::Completed,
        "already completed wake jobs must remain Completed"
    );
    let persistence = engine
        .session
        .lock()
        .await
        .as_ref()
        .expect("built session")
        .session
        .shared_persistence();
    assert!(persistence.lock().await.latest_quota_park().is_none());
    engine.dispose_kernel().await;
}

#[tokio::test]
async fn reopen_with_pause_until_reset_false_keeps_park_record_when_cancel_fails() {
    let dir = tempfile::TempDir::new().unwrap();
    let store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    let artifact_dir = dir.path().join("artifacts");
    store.register_session_artifact("park-session", &artifact_dir);
    init_park_session_file(dir.path());
    let resume_at_ms = crate::util::now_ms() + 3_600_000;
    let seeder = reopen_park_engine(dir.path(), &store);
    let active_job_id = seeder
        .create_quota_resume_job(resume_at_ms)
        .await
        .expect("seed wake job");
    seed_persisted_quota_park(dir.path(), resume_at_ms, Some(&active_job_id));
    write_pause_until_reset(dir.path(), false);

    // Block the cron store state lock so cancel fails transiently.
    let artifact_file = store
        .session_artifacts()
        .into_iter()
        .find(|(id, _)| id == "park-session")
        .map(|(_, path)| path)
        .expect("artifact path");
    let lock_path = std::path::PathBuf::from(format!("{}.lock", artifact_file.display()));
    std::fs::create_dir_all(&lock_path).expect("hold cron lock dir");

    let engine = reopen_park_engine(dir.path(), &store);
    let model = engine.resolve_model().expect("faux model");
    engine
        .ensure_core_session_async(&model)
        .await
        .expect("reopen session");

    assert!(
        !engine.is_quota_parked(),
        "pauseUntilReset=false must still leave the in-memory park cleared"
    );
    assert_eq!(
        store.list()[0].status,
        pa_core::cron::JobStatus::Active,
        "locked cancel must leave the wake active"
    );
    let persistence = engine
        .session
        .lock()
        .await
        .as_ref()
        .expect("built session")
        .session
        .shared_persistence();
    assert!(
        persistence.lock().await.latest_quota_park().is_some(),
        "failed wake cancel must not record the park as resolved"
    );

    // Clear the transient lock and reopen: the active wake now cancels and resolves.
    std::fs::remove_dir(&lock_path).expect("release cron lock dir");
    engine.retire_session_runtime().await;
    engine
        .ensure_core_session_async(&model)
        .await
        .expect("second reopen session");

    assert!(!engine.is_quota_parked());
    assert_eq!(
        store.list()[0].status,
        pa_core::cron::JobStatus::Cancelled,
        "retry reopen after lock clears must cancel the active wake"
    );
    let persistence = engine
        .session
        .lock()
        .await
        .as_ref()
        .expect("rebuilt session")
        .session
        .shared_persistence();
    assert!(persistence.lock().await.latest_quota_park().is_none());
    engine.dispose_kernel().await;
}

#[tokio::test]
async fn reopen_with_pause_until_reset_true_still_restores_active_park() {
    let dir = tempfile::TempDir::new().unwrap();
    let store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    store.register_session_artifact("park-session", &dir.path().join("artifacts"));
    init_park_session_file(dir.path());
    let resume_at_ms = crate::util::now_ms() + 3_600_000;
    let seeder = reopen_park_engine(dir.path(), &store);
    let active_job_id = seeder
        .create_quota_resume_job(resume_at_ms)
        .await
        .expect("seed wake job");
    seed_persisted_quota_park(dir.path(), resume_at_ms, Some(&active_job_id));
    write_pause_until_reset(dir.path(), true);

    let engine = reopen_park_engine(dir.path(), &store);
    let model = engine.resolve_model().expect("faux model");
    engine
        .ensure_core_session_async(&model)
        .await
        .expect("reopen session");

    assert!(
        engine.is_quota_parked(),
        "pauseUntilReset=true must still restore an unexpired active park"
    );
    assert_eq!(store.list().len(), 1);
    assert_eq!(store.list()[0].status, pa_core::cron::JobStatus::Active);
    engine.dispose_kernel().await;
}

#[tokio::test]
async fn corrupt_cron_store_keeps_persisted_quota_park_wake_without_clobbering() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = park_engine(dir.path());
    let message = quota_failure_message(Some("rate_limit"), Some(3_600_000));
    engine
        .park_for_quota_reset(&message, "abort")
        .await
        .expect("the initial park fires");
    let before = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("parked");
    let job_id = before.job_id.clone().expect("armed wake job id");

    // Seed the persisted session file with an assistant entry + quota park entry
    // referencing `job_id`, then corrupt `scheduled-jobs.json`.
    let session_file = dir.path().join("session.jsonl");
    let manager = std::sync::Arc::new(tokio::sync::Mutex::new(
        pa_core::session::manager::SessionManager::open(dir.path(), dir.path(), &session_file),
    ));
    manager
        .lock()
        .await
        .append_message(pa_types::session::AgentMessage::Assistant(
            pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: "seed".to_string(),
                        text_signature: None,
                        rest: Map::default(),
                    },
                )],
                api: "faux".to_string(),
                provider: "faux".to_string(),
                model: "faux-1".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 2,
                rest: Map::default(),
            },
        ))
        .expect("seed assistant entry");
    engine
        .append_quota_park_entry(
            Some(std::sync::Arc::clone(&manager)),
            before.resume_at_ms,
            before.park_count,
            Some(&job_id),
            Some("battery"),
        )
        .await
        .expect("persist park entry");

    let jobs_file = dir
        .path()
        .join("artifacts")
        .join(pa_core::cron::store::SESSION_SCHEDULED_JOBS_FILENAME);
    let corrupt = b"{corrupt scheduled jobs";
    std::fs::write(&jobs_file, corrupt).unwrap();

    // Repeat failure while parked must fail closed: keep the existing wake id
    // and never overwrite the corrupt cron store.
    let repeat = engine
        .park_for_quota_reset(&message, "abort")
        .await
        .expect("still parked");
    assert!(repeat
        .status_message
        .starts_with("Session is parked until "));
    let after = engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("still parked");
    assert_eq!(after.job_id.as_deref(), Some(job_id.as_str()));
    assert_eq!(std::fs::read(&jobs_file).unwrap(), corrupt);

    // Restoring the park from disk in a fresh engine with a corrupt cron store
    // must keep the persisted wake id instead of treating it as missing or overwriting it.
    let restored_store =
        std::sync::Arc::new(pa_core::cron::store::AgentCronJobStore::for_session_artifacts());
    restored_store.register_session_artifact("park-session", &dir.path().join("artifacts"));
    let restored_engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: dir.path().join("agent"),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: Some(session_file.clone()),
            faux_script: Some(serde_json::json!({ "responses": ["ack"] }).to_string()),
            supervisor_link: Some(SupervisorLinkConfig {
                socket_path: dir.path().join("supervisor.sock"),
                active_session_id: "active-park".to_string(),
                worker_token: "token".to_string(),
            }),
            telemetry_disabled: None,
            cron_store: Some(pa_core::session_engine::runtime_wiring::KernelCronWiring {
                store: restored_store,
                binding: None,
                mutation_hook: None,
            }),
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    restored_engine.register_arc();
    let model = restored_engine.resolve_model().expect("faux model");
    restored_engine
        .ensure_core_session_async(&model)
        .await
        .expect("restore core session");
    let restored = restored_engine
        .quota_park
        .lock()
        .expect("park state")
        .clone()
        .expect("park restored");
    assert_eq!(restored.job_id.as_deref(), Some(job_id.as_str()));
    assert_eq!(std::fs::read(&jobs_file).unwrap(), corrupt);
    let reopened =
        pa_core::session::manager::SessionManager::open(dir.path(), dir.path(), &session_file);
    assert_eq!(
        reopened
            .latest_quota_park()
            .and_then(|entry| entry.job_id)
            .as_deref(),
        Some(job_id.as_str()),
        "restore must not append a null jobId entry over the persisted wake id"
    );
}
