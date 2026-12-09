use super::{
    AgentSessionEngine, QuotaParkState, QUOTA_WAKE_MAX_RETRIES, QUOTA_WAKE_RETRY_DELAY_MS,
};

impl AgentSessionEngine {
    pub(in crate::agent_engine) fn park_policy(
        &self,
    ) -> pa_core::session_engine::provider_park::ProviderParkPolicy {
        pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir)
            .get_provider_park_policy()
    }

    pub fn is_quota_parked(&self) -> bool {
        self.quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub(in crate::agent_engine) async fn create_quota_resume_job(
        &self,
        resume_at_ms: u64,
    ) -> Option<String> {
        let wiring = self.cron_wiring()?;
        let binding = self.kernel_cron_binding()?;
        let schedule_text = format!(
            "at {}",
            pa_core::session::manager::format_iso(resume_at_ms as i64)
        );
        let job = wiring
            .store
            .create(&pa_core::cron::store::CreateAgentCronJobInput {
                active_session_id: binding.active_session_id.clone(),
                session_id: binding.session_id.clone(),
                session_file: binding.session_file.clone(),
                cwd: binding.cwd.clone(),
                source: Some("quota_resume".to_string()),
                label: Some(
                    pa_core::session_engine::provider_park::QUOTA_RESUME_CRON_LABEL.to_string(),
                ),
                prompt: pa_core::session_engine::provider_park::QUOTA_RESUME_MARKER_TEXT
                    .to_string(),
                schedule_text,
                now: Some(crate::util::now_ms()),
                ..Default::default()
            })
            .ok()?;
        if let Some(hook) = &wiring.mutation_hook {
            let mutation = pa_core::session_engine::host_requests::RlmHeartbeatMutation {
                job: job.clone(),
                drop_queued: false,
            };
            hook(mutation).await;
        }
        Some(job.id)
    }

    pub(in crate::agent_engine) fn cancel_quota_resume_job(&self, job_id: &str) -> bool {
        let Some(wiring) = self.cron_wiring() else {
            return false;
        };
        let jobs = match wiring.store.try_list() {
            Ok(jobs) => jobs,
            Err(error) => {
                eprintln!("failed to read cron store while cancelling quota resume job: {error}");
                return false;
            }
        };
        let matches_job = jobs
            .iter()
            .any(|job| job.id == job_id && job.status == pa_core::cron::JobStatus::Active);
        if matches_job {
            if let Err(error) = wiring.store.cancel(job_id, crate::util::now_ms()) {
                eprintln!("failed to cancel quota resume job: {error}");
                return false;
            }
        }
        true
    }

    pub(in crate::agent_engine) async fn park_for_quota_reset(
        &self,
        message: &pa_agent::types::AssistantMessage,
        abort: &str,
    ) -> Option<pa_core::session_engine::provider_park::ProviderParkOutcome> {
        use pa_core::session_engine::provider_park::{
            is_quota_block_failure, provider_park_decision, quota_failure_reset_ms,
            quota_parked_final_error, NoParkReason, ProviderParkDecision, ProviderParkOutcome,
        };
        let error = message
            .error_message
            .as_deref()
            .unwrap_or("unknown error")
            .to_string();
        if !is_quota_block_failure(message) {
            return None;
        }
        let reset_ms = quota_failure_reset_ms(message);
        let policy = self.park_policy();
        let existing = self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let now_ms = crate::util::now_ms();
        if let Some(park) = &existing {
            let wake_armed = match park.job_id.as_deref() {
                Some(job_id) => match self.quota_wake_job_active(job_id) {
                    Ok(active) => active,
                    Err(error) => {
                        eprintln!(
                            "pa-daemon: failed to read cron store while checking quota wake job: {error}"
                        );
                        true
                    }
                },
                None => false,
            };
            if park.resume_at_ms > now_ms {
                let (resume_at_ms, job_id) = if wake_armed {
                    (park.resume_at_ms, park.job_id.clone())
                } else {
                    let rebuilt = self.create_quota_resume_job(park.resume_at_ms).await?;
                    (park.resume_at_ms, Some(rebuilt))
                };
                if park.job_id != job_id {
                    *self
                        .quota_park
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(QuotaParkState {
                            park_count: park.park_count,
                            resume_at_ms,
                            job_id: job_id.clone(),
                            wake_retries: park.wake_retries,
                        });
                    if let Err(write_error) = self
                        .append_quota_park_entry(
                            self.installed_persistence().await,
                            resume_at_ms,
                            park.park_count,
                            job_id.as_deref(),
                            Some(message.provider.as_str()),
                        )
                        .await
                    {
                        eprintln!(
                            "pa-daemon: quota park wake-rebuild entry write failed: {write_error}"
                        );
                    }
                }
                let resume_at_iso = pa_core::session::manager::format_iso(resume_at_ms as i64);
                return Some(ProviderParkOutcome {
                    status_message: format!(
                        "Session is parked until {resume_at_iso} waiting for the provider usage reset; this turn ended without a retry: {error}",
                    ),
                });
            }
        }
        let parks_used = existing.as_ref().map_or(0, |park| park.park_count);
        let resume_after_ms = match provider_park_decision(parks_used, reset_ms, &policy) {
            ProviderParkDecision::Park { resume_after_ms } => resume_after_ms,
            ProviderParkDecision::None {
                reason: NoParkReason::NoReset,
            } => {
                let park = existing.filter(|park| park.resume_at_ms <= now_ms)?;
                return self.recover_quota_park_wake(park, &error).await;
            }
            ProviderParkDecision::None {
                reason: NoParkReason::Disabled | NoParkReason::ParkBudget,
            } => {
                let park = existing.filter(|park| park.resume_at_ms <= now_ms)?;
                if let Some(job_id) = &park.job_id {
                    self.cancel_quota_resume_job(job_id);
                }
                *self
                    .quota_park
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return None;
            }
        };
        let resume_at_ms = now_ms.saturating_add(resume_after_ms);
        if let Some(job_id) = existing.as_ref().and_then(|park| park.job_id.as_deref()) {
            self.cancel_quota_resume_job(job_id);
        }
        let job_id = self.create_quota_resume_job(resume_at_ms).await?;
        let park_count = parks_used + 1;
        if let Err(write_error) = self
            .append_quota_park_entry(
                self.installed_persistence().await,
                resume_at_ms,
                park_count,
                Some(job_id.as_str()),
                Some(message.provider.as_str()),
            )
            .await
        {
            self.cancel_quota_resume_job(&job_id);
            eprintln!(
                "pa-daemon: quota park entry write failed, the park is declined: {write_error}"
            );
            return None;
        }
        let state = QuotaParkState {
            park_count,
            resume_at_ms,
            job_id: Some(job_id.clone()),
            wake_retries: existing.as_ref().map_or(0, |park| park.wake_retries),
        };
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
        Some(ProviderParkOutcome {
            status_message: quota_parked_final_error(abort, resume_at_ms, &error),
        })
    }

    async fn recover_quota_park_wake(
        &self,
        park: QuotaParkState,
        error: &str,
    ) -> Option<pa_core::session_engine::provider_park::ProviderParkOutcome> {
        let retries = park.wake_retries + 1;
        if retries > QUOTA_WAKE_MAX_RETRIES {
            if let Some(job_id) = &park.job_id {
                self.cancel_quota_resume_job(job_id);
            }
            self.append_quota_resume_entry("wake-error").await;
            *self
                .quota_park
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return None;
        }
        let resume_at_ms = crate::util::now_ms().saturating_add(QUOTA_WAKE_RETRY_DELAY_MS);
        let job_id = self.create_quota_resume_job(resume_at_ms).await?;
        if let Err(write_error) = self
            .append_quota_park_entry(
                self.installed_persistence().await,
                resume_at_ms,
                park.park_count,
                Some(job_id.as_str()),
                None,
            )
            .await
        {
            self.cancel_quota_resume_job(&job_id);
            eprintln!(
                "pa-daemon: quota park entry write failed, the re-armed wake is dropped: {write_error}"
            );
            *self
                .quota_park
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return None;
        }
        let state = QuotaParkState {
            park_count: park.park_count,
            resume_at_ms,
            job_id: Some(job_id.clone()),
            wake_retries: retries,
        };
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
        let resume_at_iso = pa_core::session::manager::format_iso(resume_at_ms as i64);
        Some(pa_core::session_engine::provider_park::ProviderParkOutcome {
            status_message: format!(
                "Session is parked until {resume_at_iso} waiting for the provider usage reset; this turn ended without a retry: {error}"
            ),
        })
    }

    pub(super) async fn append_quota_resume_entry(&self, outcome: &str) {
        self.append_quota_resume_entry_for(self.installed_persistence().await, outcome)
            .await;
    }

    pub(in crate::agent_engine) async fn append_quota_resume_entry_for(
        &self,
        persistence: Option<
            std::sync::Arc<tokio::sync::Mutex<pa_core::session::manager::SessionManager>>,
        >,
        outcome: &str,
    ) {
        let Some(persistence) = persistence else {
            return;
        };
        let mut session = persistence.lock().await;
        if let Err(write_error) = session.append_custom_entry(
            pa_core::session_engine::provider_park::PROVIDER_QUOTA_RESUME_ENTRY,
            Some(serde_json::json!({ "outcome": outcome })),
        ) {
            eprintln!(
                "pa-daemon: quota resume entry write failed (outcome {outcome}): {write_error}"
            );
        }
    }

    pub(in crate::agent_engine) fn quota_wake_job_active(
        &self,
        job_id: &str,
    ) -> anyhow::Result<bool> {
        let Some(wiring) = self.cron_wiring() else {
            return Ok(false);
        };
        Ok(wiring
            .store
            .try_list()?
            .iter()
            .any(|job| job.id == job_id && job.status == pa_core::cron::JobStatus::Active))
    }

    pub(in crate::agent_engine) async fn append_quota_park_entry(
        &self,
        persistence: Option<
            std::sync::Arc<tokio::sync::Mutex<pa_core::session::manager::SessionManager>>,
        >,
        resume_at_ms: u64,
        park_count: u32,
        job_id: Option<&str>,
        provider: Option<&str>,
    ) -> std::io::Result<()> {
        let data = serde_json::json!({
            "resumeAt": pa_core::session::manager::format_iso(resume_at_ms as i64),
            "parkCount": park_count,
            "jobId": job_id,
            "provider": provider,
        });
        let Some(persistence) = persistence else {
            return Ok(());
        };
        let mut session = persistence.lock().await;
        session
            .append_custom_entry(
                pa_core::session_engine::provider_park::PROVIDER_QUOTA_PARK_ENTRY,
                Some(data),
            )
            .map(|_| ())
    }

    async fn installed_persistence(
        &self,
    ) -> Option<std::sync::Arc<tokio::sync::Mutex<pa_core::session::manager::SessionManager>>> {
        self.session
            .lock()
            .await
            .as_ref()
            .map(|engine| engine.session.shared_persistence())
    }

    pub(in crate::agent_engine) async fn resume_quota_park(&self, wake_probe: bool) {
        let park = self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(park) = park else {
            return;
        };
        if let Some(job_id) = &park.job_id {
            self.cancel_quota_resume_job(job_id);
        }
        let outcome = if wake_probe { "wake" } else { "early" };
        self.append_quota_resume_entry(outcome).await;
        if wake_probe {
            return;
        }
        if let Some(sink) = self
            .goal_admission_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            sink(crate::engine::GoalTurnEndWork::Continuation(
                crate::engine::GoalContinuation {
                    request: crate::engine::PromptRequest {
                        message: pa_core::session_engine::provider_park::QUOTA_RESUME_MARKER_TEXT
                            .to_string(),
                        images: Vec::new(),
                        source: "user".to_string(),
                        agent_message_id: None,
                        custom_message: None,
                        batch: Vec::new(),
                    },
                    goal_update: None,
                    pending_handle: None,
                },
            ));
        }
    }
}
