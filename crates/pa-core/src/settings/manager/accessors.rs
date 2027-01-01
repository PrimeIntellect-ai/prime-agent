use super::{IdleEviction, SettingsManager, DEFAULT_IDLE_EVICTION_MINUTES};
use crate::settings::types::{
    QueueModeSetting, ThinkingLevelSetting, TransportSetting, UpdateChannel,
};

impl SettingsManager {
    /// `markdown.codeBlockIndent`: the string the chat markdown renderer
    /// indents fenced code blocks by (TS default: two spaces).
    #[must_use]
    pub fn get_code_block_indent(&self) -> String {
        self.settings()
            .markdown
            .as_ref()
            .and_then(|markdown| markdown.code_block_indent.clone())
            .unwrap_or_else(|| "  ".to_string())
    }

    /// `terminal.fullscreenMouse`: whether the fullscreen transcript
    /// surface enables mouse tracking and wheel scrolling.
    #[must_use]
    pub fn get_fullscreen_mouse(&self) -> bool {
        self.settings()
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.fullscreen_mouse)
            .unwrap_or(true)
    }

    /// `terminal.showImages`: whether image blocks in tool results render
    /// their type/dimension metadata rows (TS default: true).
    #[must_use]
    pub fn get_show_images(&self) -> bool {
        self.settings()
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.show_images)
            .unwrap_or(true)
    }

    /// `treeFilterMode`: the `/tree` selector's initial filter; an unset
    /// or invalid value falls back to `user-only` (the TS default).
    #[must_use]
    pub fn get_tree_filter_mode(&self) -> String {
        let mode = self.settings().tree_filter_mode.clone().unwrap_or_default();
        let valid = ["default", "no-tools", "user-only", "labeled-only", "all"];
        if valid.contains(&mode.as_str()) && !mode.is_empty() {
            mode
        } else {
            "user-only".to_string()
        }
    }

    /// `chatDetail`: the conversation-detail level the chat starts at; an unset or
    /// invalid value falls back to `overview` (operator directive 2026-09-28).
    #[must_use]
    pub fn get_chat_detail(&self) -> String {
        match self.settings().chat_detail.as_deref() {
            Some("details") => "details",
            Some("all") => "all",
            _ => "overview",
        }
        .to_string()
    }

    /// `agentsViewDetail`: the agents-view row mode; an unset or invalid
    /// value falls back to `concise`.
    #[must_use]
    pub fn get_agents_view_detail(&self) -> String {
        match self.settings().agents_view_detail.as_deref() {
            Some("details") => "details",
            Some("all") => "all",
            _ => "concise",
        }
        .to_string()
    }

    #[must_use]
    pub fn get_branch_summary_skip_prompt(&self) -> bool {
        self.settings()
            .branch_summary
            .as_ref()
            .and_then(|branch_summary| branch_summary.skip_prompt)
            .unwrap_or(false)
    }

    /// The global shown flag with the legacy global completed flag as fallback.
    #[must_use]
    pub fn get_onboarding_shown(&self) -> bool {
        self.global
            .onboarding_shown
            .or(self.global.onboarding_completed)
            .unwrap_or(false)
    }

    /// The auto-compaction toggle, on until the user opts out.
    #[must_use]
    pub fn get_compaction_enabled(&self) -> bool {
        self.merged
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.enabled)
            .unwrap_or(true)
    }

    /// Trace uploads require global opt-in. Project and runtime settings can only disable them.
    #[must_use]
    pub fn get_agent_traces_enabled(&self) -> bool {
        self.global
            .agent_traces
            .as_ref()
            .is_some_and(|traces| traces.enabled == Some(true))
            && [
                self.project.agent_traces.as_ref(),
                self.runtime_overrides.agent_traces.as_ref(),
            ]
            .iter()
            .all(|scope| scope.and_then(|traces| traces.enabled).unwrap_or(true))
    }

    /// Whether the user has made a global trace-sharing choice.
    #[must_use]
    pub fn agent_traces_choice_written(&self) -> bool {
        self.global
            .agent_traces
            .as_ref()
            .and_then(|traces| traces.enabled)
            .is_some()
    }

    // -- getters with TS semantics ------------------------------------------

    #[must_use]
    pub fn get_default_provider(&self) -> Option<&str> {
        self.merged.default_provider.as_deref()
    }

    #[must_use]
    pub fn get_default_model(&self) -> Option<&str> {
        self.merged.default_model.as_deref()
    }

    /// Model for `rlm.spawn` without a pinned model; unset inherits parent.
    #[must_use]
    pub fn get_subagent_default_model(&self) -> Option<String> {
        self.merged
            .subagent_default_model
            .as_ref()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
    }

    #[must_use]
    pub fn get_auxiliary_model(&self) -> Option<&str> {
        self.merged.auxiliary_model.as_deref()
    }

    /// The "provider/model-id" (or bare id) reference serving image turns on models
    /// without image input; malformed values behave as unset and the refusal names the setting.
    #[must_use]
    pub fn get_image_model(&self) -> Option<String> {
        self.merged
            .image_model
            .as_ref()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
    }

    /// The daemon-level model allowlist (settings `allowedModels`), enforced at every
    /// daemon model resolution — a model outside fails loudly, never a fallback.
    /// Rust-only guardrail; `None` is unrestricted; global scope only, so a project
    /// cannot weaken a box-level pin; a list that trims to empty behaves as unset.
    #[must_use]
    pub fn get_allowed_models(&self) -> Option<Vec<String>> {
        let patterns = self.global.allowed_models.as_ref()?;
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();
        (!patterns.is_empty()).then_some(patterns)
    }

    #[must_use]
    pub fn get_configured_default_service_tier(&self) -> Option<pa_types::ai::ServiceTier> {
        use pa_types::ai::ServiceTier;
        self.merged
            .default_service_tier
            .as_deref()
            .and_then(|value| match value.trim().to_lowercase().as_str() {
                "auto" => Some(ServiceTier::Auto),
                "flex" => Some(ServiceTier::Flex),
                "scale" => Some(ServiceTier::Scale),
                "priority" => Some(ServiceTier::Priority),
                "default" => Some(ServiceTier::Default),
                _ => None,
            })
    }

    #[must_use]
    pub fn get_default_service_tier(&self) -> pa_types::ai::ServiceTier {
        self.get_configured_default_service_tier()
            .unwrap_or(pa_types::ai::ServiceTier::Default)
    }

    #[must_use]
    pub fn get_recent_models(&self) -> Vec<String> {
        self.merged.recent_models.clone().unwrap_or_default()
    }

    /// The default time limit for user `python_repl` cells, in
    /// milliseconds (`0` disables; the default is 60s). Daemonless
    /// sessions never arm it.
    #[must_use]
    pub fn get_python_cell_timeout_ms(&self) -> u64 {
        self.merged
            .python_cell_timeout_ms
            .unwrap_or(crate::settings::types::DEFAULT_PYTHON_CELL_TIMEOUT_MS)
    }

    /// Explicit override for `await bash(cmd)` inline wait timeout in
    /// milliseconds (`bashAwaitTimeoutMs`). `None` uses dynamic scaling.
    #[must_use]
    pub fn get_bash_await_timeout_ms(&self) -> Option<u64> {
        self.merged.bash_await_timeout_ms.filter(|ms| *ms > 0)
    }

    /// The agent-inbox kill switch (`agentInbox.enabled`, default on):
    /// `false` restores direct notice-row steering. Global scope only, so a
    /// project cannot flip the daemon's delivery route.
    #[must_use]
    pub fn get_agent_inbox_enabled(&self) -> bool {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.enabled)
            .unwrap_or(true)
    }

    /// The inbox reminder's repeat interval in milliseconds
    /// (`agentInbox.reminderIntervalMs`; default 10 minutes, `0`
    /// disables the reminder). Global scope only, so a project cannot
    /// drive the reminder loop.
    #[must_use]
    pub fn get_agent_inbox_reminder_interval_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.reminder_interval_ms)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS)
    }

    /// The idle wake debounce window in milliseconds
    /// (`agentInbox.idleDebounceMs`; default 5 s). Global scope only, like
    /// the other `agentInbox` keys.
    #[must_use]
    pub fn get_agent_inbox_idle_debounce_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.idle_debounce_ms)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_IDLE_DEBOUNCE_MS)
    }

    /// How long an idle wake caused only by successful bash completions is
    /// held (`agentInbox.successHoldMs`; default 30 s). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_success_hold_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.success_hold_ms)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_SUCCESS_HOLD_MS)
    }

    /// The inbox routing mode (`agentInbox.mode`, default `auto`). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_mode(&self) -> crate::settings::types::AgentInboxMode {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.mode)
            .unwrap_or_default()
    }

    /// Active-agent count at or above which `auto` mode switches to pull-mode
    /// inbox (`agentInbox.swarmAgentThreshold`, default 16). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_swarm_agent_threshold(&self) -> usize {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.swarm_agent_threshold)
            .filter(|n| *n > 0)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_SWARM_AGENT_THRESHOLD)
    }

    /// Burst notice arrival count within `burstWindowMs` that switches `auto`
    /// mode to pull-mode inbox (`agentInbox.burstThreshold`, default 4). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_burst_threshold(&self) -> usize {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.burst_threshold)
            .filter(|n| *n > 0)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_BURST_THRESHOLD)
    }

    /// Sliding window in milliseconds for burst detection
    /// (`agentInbox.burstWindowMs`, default 5000). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_burst_window_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.burst_window_ms)
            .filter(|ms| *ms > 0)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_BURST_WINDOW_MS)
    }

    /// The steering queue's delivery mode: `all` co-delivers every queued message at
    /// the next turn boundary; `one-at-a-time` delivers one per turn.
    #[must_use]
    pub fn get_steering_mode(&self) -> QueueModeSetting {
        self.merged.steering_mode.unwrap_or(QueueModeSetting::All)
    }

    #[must_use]
    pub fn get_follow_up_mode(&self) -> QueueModeSetting {
        self.merged
            .follow_up_mode
            .unwrap_or(QueueModeSetting::OneAtATime)
    }

    #[must_use]
    pub fn get_theme(&self) -> Option<&str> {
        self.merged.theme.as_deref()
    }

    /// Global-only read of the two known values; anything else is unset.
    #[must_use]
    pub fn get_update_channel(&self) -> Option<UpdateChannel> {
        self.global.update_channel
    }

    #[must_use]
    pub fn get_default_thinking_level(&self) -> Option<ThinkingLevelSetting> {
        self.merged.default_thinking_level
    }

    /// The default delegation effort (`defaultSubagentEffort`): the prompt
    /// layer a session without an explicit flag or spawn override gets.
    #[must_use]
    pub fn get_default_subagent_effort(&self) -> Option<pa_types::ai::SubagentEffort> {
        self.merged.default_subagent_effort
    }

    /// The shared provider retry policy from settings.
    #[must_use]
    pub fn get_provider_retry_policy(
        &self,
    ) -> crate::session_engine::provider_retry::ProviderRetryPolicy {
        crate::session_engine::provider_retry::ProviderRetryPolicy {
            enabled: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.enabled)
                .unwrap_or(true),
            max_retries: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.max_retries)
                .map_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .max_retries,
                    |retries| retries.min(u64::from(u32::MAX)) as u32,
                ),
            base_delay_ms: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.base_delay_ms)
                .unwrap_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .base_delay_ms,
                ),
            max_retry_delay_ms: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.provider.as_ref())
                .and_then(|provider| provider.max_retry_delay_ms)
                .unwrap_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .max_retry_delay_ms,
                ),
            max_delay_ms: crate::session_engine::provider_retry::UNBOUNDED_BACKOFF_MS,
        }
    }

    /// The provider-failover policy from settings (`retry.failover`).
    #[must_use]
    pub fn get_provider_failover_policy(
        &self,
    ) -> crate::session_engine::provider_failover::ProviderFailoverPolicy {
        let defaults = crate::session_engine::provider_failover::DEFAULT_PROVIDER_FAILOVER_POLICY;
        let failover = self
            .merged
            .retry
            .as_ref()
            .and_then(|retry| retry.failover.as_ref());
        crate::session_engine::provider_failover::ProviderFailoverPolicy {
            enabled: failover
                .and_then(|failover| failover.enabled)
                .unwrap_or(defaults.enabled),
            max_retries: failover
                .and_then(|failover| failover.max_retries)
                .map_or(defaults.max_retries, |retries| {
                    retries.min(u64::from(u32::MAX)) as u32
                }),
            base_delay_ms: failover
                .and_then(|failover| failover.base_delay_ms)
                .unwrap_or(defaults.base_delay_ms),
            max_delay_ms: failover
                .and_then(|failover| failover.max_delay_ms)
                .unwrap_or(defaults.max_delay_ms),
        }
    }

    /// The quota-park policy from settings (`retry.provider.waitForUsage`): the
    /// park toggle, per-park ceiling (clamped to one week), and per-episode budget.
    #[must_use]
    pub fn get_provider_park_policy(
        &self,
    ) -> crate::session_engine::provider_park::ProviderParkPolicy {
        let defaults = crate::session_engine::provider_park::DEFAULT_PROVIDER_PARK_POLICY;
        let wait = self
            .merged
            .retry
            .as_ref()
            .and_then(|retry| retry.provider.as_ref())
            .and_then(|provider| provider.wait_for_usage.as_ref());
        crate::session_engine::provider_park::ProviderParkPolicy {
            pause_until_reset: wait
                .and_then(|wait| wait.pause_until_reset)
                .unwrap_or(defaults.pause_until_reset),
            max_pause_ms: wait
                .and_then(|wait| wait.max_pause_ms)
                .unwrap_or(defaults.max_pause_ms),
            max_parks: wait
                .and_then(|wait| wait.max_parks)
                .map_or(defaults.max_parks, |parks| {
                    parks.min(u64::from(u32::MAX)) as u32
                }),
        }
    }

    #[must_use]
    pub fn get_rlm_max_depth(&self) -> Option<u64> {
        self.global.rlm_max_depth
    }

    /// `number | "off" | "none"` -> finite minutes or Off; malformed falls
    /// back to the default (90).
    #[must_use]
    pub fn get_idle_eviction(&self) -> IdleEviction {
        match &self.global.idle_eviction_minutes {
            Some(serde_json::Value::String(text)) if text == "off" || text == "none" => {
                IdleEviction::Off
            }
            Some(serde_json::Value::Number(number)) => {
                if let Some(minutes) = number.as_u64() {
                    if minutes > 0 {
                        return IdleEviction::Minutes(minutes);
                    }
                }
                IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
            }
            _ => IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES),
        }
    }

    #[must_use]
    pub fn get_transport(&self) -> TransportSetting {
        self.merged.transport.unwrap_or(TransportSetting::Auto)
    }

    /// `telemetry.enabled` when any scope sets it (`None`: nothing set, the
    /// default-on posture), resolved like [`Self::get_telemetry_enabled`].
    #[must_use]
    pub fn telemetry_enabled_setting(&self) -> Option<bool> {
        let set = [
            self.global.telemetry.as_ref(),
            self.project.telemetry.as_ref(),
            self.runtime_overrides.telemetry.as_ref(),
        ]
        .iter()
        .any(|scope| scope.and_then(|t| t.enabled).is_some());
        set.then(|| self.get_telemetry_enabled())
    }

    /// Telemetry is enabled only when every scope says so (default true).
    #[must_use]
    pub fn get_telemetry_enabled(&self) -> bool {
        [
            self.global.telemetry.as_ref(),
            self.project.telemetry.as_ref(),
            self.runtime_overrides.telemetry.as_ref(),
        ]
        .iter()
        .all(|scope| scope.and_then(|t| t.enabled).unwrap_or(true))
    }

    #[must_use]
    pub fn get_telemetry_notice_shown(&self) -> bool {
        self.runtime_overrides
            .telemetry
            .as_ref()
            .and_then(|t| t.notice_shown)
            .or_else(|| self.global.telemetry.as_ref().and_then(|t| t.notice_shown))
            .unwrap_or(false)
    }

    /// `requestTiming`: unset means OFF — the per-request timing timeline
    /// is opt-in, exactly the TS default.
    #[must_use]
    pub fn get_request_timing(&self) -> bool {
        self.merged.request_timing.unwrap_or(false)
    }

    #[must_use]
    pub fn get_session_dir(&self) -> Option<std::path::PathBuf> {
        let session_dir = self.merged.session_dir.as_ref()?;
        let home = pa_types::platform::home_dir()?;
        Some(if session_dir == "~" {
            home
        } else if let Some(rest) = session_dir.strip_prefix("~/") {
            home.join(rest)
        } else {
            session_dir.into()
        })
    }
}
