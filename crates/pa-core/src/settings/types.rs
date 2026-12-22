//! Settings types. All fields optional; JSON values of the wrong type load
//! as `None` (the TS access-time typechecks), never a load error.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MermaidRenderingMode {
    Off,
    Final,
    Streaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    Stable,
    Nightly,
}

/// Thinking levels in wire form ("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingLevelSetting {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevelSetting {
    /// The reverse of [`ThinkingLevelSetting::model_level`]: a live switch (daemon
    /// `set_thinking_level`) persists a model-vocabulary level as the settings default.
    #[must_use]
    pub fn from_model_level(level: pa_types::ai::ModelThinkingLevel) -> ThinkingLevelSetting {
        match level {
            pa_types::ai::ModelThinkingLevel::Off => ThinkingLevelSetting::Off,
            pa_types::ai::ModelThinkingLevel::Minimal => ThinkingLevelSetting::Minimal,
            pa_types::ai::ModelThinkingLevel::Low => ThinkingLevelSetting::Low,
            pa_types::ai::ModelThinkingLevel::Medium => ThinkingLevelSetting::Medium,
            pa_types::ai::ModelThinkingLevel::High => ThinkingLevelSetting::High,
            pa_types::ai::ModelThinkingLevel::Xhigh => ThinkingLevelSetting::Xhigh,
            pa_types::ai::ModelThinkingLevel::Max => ThinkingLevelSetting::Max,
        }
    }

    /// The same level in the shared model vocabulary: the settings default
    /// feeds session thinking-level resolution.
    #[must_use]
    pub fn model_level(self) -> pa_types::ai::ModelThinkingLevel {
        match self {
            ThinkingLevelSetting::Off => pa_types::ai::ModelThinkingLevel::Off,
            ThinkingLevelSetting::Minimal => pa_types::ai::ModelThinkingLevel::Minimal,
            ThinkingLevelSetting::Low => pa_types::ai::ModelThinkingLevel::Low,
            ThinkingLevelSetting::Medium => pa_types::ai::ModelThinkingLevel::Medium,
            ThinkingLevelSetting::High => pa_types::ai::ModelThinkingLevel::High,
            ThinkingLevelSetting::Xhigh => pa_types::ai::ModelThinkingLevel::Xhigh,
            ThinkingLevelSetting::Max => pa_types::ai::ModelThinkingLevel::Max,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueModeSetting {
    All,
    #[serde(alias = "oneAtATime")]
    OneAtATime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportSetting {
    Auto,
    Sse,
    WebSocket,
    #[serde(rename = "websocket-cached")]
    WebSocketCached,
}

impl TransportSetting {
    /// The provider transport this setting asks for.
    #[must_use]
    pub fn provider_transport(self) -> pa_agent::types::Transport {
        match self {
            Self::Auto => pa_agent::types::Transport::Auto,
            Self::Sse => pa_agent::types::Transport::Sse,
            Self::WebSocket => pa_agent::types::Transport::Websocket,
            Self::WebSocketCached => pa_agent::types::Transport::WebsocketCached,
        }
    }
}

fn deserialize_threshold_percent<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_f64()
        .filter(|percent| pa_types::compaction::is_valid_threshold_percent(*percent)))
}

/// `number | "unlimited"` autonomous limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AutonomousLimitSetting {
    Number(f64),
    Unlimited(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    pub enabled: Option<bool>,
    /// Percentage ceiling for automatic compaction; invalid values behave as unset.
    #[serde(default, deserialize_with = "deserialize_threshold_percent")]
    pub threshold_percent: Option<f64>,
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
    pub agent_callable: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummarySettings {
    pub reserve_tokens: Option<u64>,
    pub skip_prompt: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRefineSettings {
    pub enabled: Option<bool>,
    pub turn_interval: Option<u64>,
    pub compact: Option<bool>,
    pub cooldown_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderWaitSettings {
    pub enabled: Option<bool>,
    pub base_delay_ms: Option<u64>,
    pub max_delay_ms: Option<u64>,
    pub max_attempts: Option<u64>,
    pub max_wait_ms: Option<u64>,
    /// Park sessions for provider-reported resets beyond the bounded wait (default true).
    pub pause_until_reset: Option<bool>,
    /// Maximum single park duration (default 24h, clamped to 7d).
    pub max_pause_ms: Option<u64>,
    /// Maximum parks per quota episode (default 8).
    pub max_parks: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRetrySettings {
    pub timeout_ms: Option<u64>,
    pub max_retry_delay_ms: Option<u64>,
    pub wait_for_usage: Option<ProviderWaitSettings>,
}

/// Provider-failover settings (`retry.failover`): when another configured
/// provider serves the same model, a provider that exhausts its quick
/// retries hands the turn to the next one instead of failing it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryFailoverSettings {
    pub enabled: Option<bool>,
    /// Retries per provider before switching (default 5).
    pub max_retries: Option<u64>,
    /// First backoff delay, doubling each retry (default 1000ms).
    pub base_delay_ms: Option<u64>,
    /// Backoff ceiling per retry (default 30000ms).
    pub max_delay_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrySettings {
    pub enabled: Option<bool>,
    pub max_retries: Option<u64>,
    pub base_delay_ms: Option<u64>,
    pub failover: Option<RetryFailoverSettings>,
    pub provider: Option<ProviderRetrySettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSettings {
    pub show_images: Option<bool>,
    pub clear_on_shrink: Option<bool>,
    pub show_terminal_progress: Option<bool>,
    pub fullscreen_mouse: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSettings {
    pub auto_resize: Option<bool>,
    pub block_images: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgetsSettings {
    pub minimal: Option<u64>,
    pub low: Option<u64>,
    pub medium: Option<u64>,
    pub high: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutonomousSettings {
    pub max_continuations: Option<AutonomousLimitSetting>,
    pub max_turns: Option<AutonomousLimitSetting>,
    pub max_tokens: Option<AutonomousLimitSetting>,
    pub timeout_ms: Option<AutonomousLimitSetting>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownSettings {
    pub code_block_indent: Option<String>,
    pub mermaid: Option<MermaidRenderingMode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundledSkillsSettings {
    pub websearch: Option<bool>,
}

/// `webSearchProvider`: the service the bundled websearch skill queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchProvider {
    #[default]
    Serper,
    /// You.com Eco Search.
    Eco,
}

impl WebSearchProvider {
    /// The provider's id: its settings value, its auth-store slot, and the
    /// kernel's `PRIME_AGENT_WEBSEARCH_PROVIDER` value.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            WebSearchProvider::Serper => crate::auth::SERPER_CREDENTIAL_ID,
            WebSearchProvider::Eco => crate::auth::ECO_CREDENTIAL_ID,
        }
    }

    /// The environment variable whose nonblank value overrides the stored key.
    #[must_use]
    pub fn api_key_env(self) -> &'static str {
        match self {
            WebSearchProvider::Serper => "SERPER_API_KEY",
            WebSearchProvider::Eco => "YOU_API_KEY",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarningSettings {
    pub anthropic_extra_usage: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTracesSettings {
    pub enabled: Option<bool>,
}

/// `factory` (the agent factory's opt-in gate): `factory.enabled` is
/// unset/false by default, and the `/factory on` client command persists
/// it. Both the daemon's `factory_activity` lane advertisement and the
/// kernel's factory gate read the same shared settings key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactorySettings {
    pub enabled: Option<bool>,
}

/// `bots` (the hosted-sandbox spawn opt-in): `bots.enabled` is
/// unset/false by default, and the `/bots on` client command persists
/// it. The daemon's sandbox-admission gate reads the same shared
/// settings key before any provisioning. `bots.github` (default on)
/// gives new bots GitHub access, and `bots.gitIdentity` overrides the
/// git author the bots commit as. `bots.inject.<name>` (default on)
/// turns off one credential's injection into new bots; `<name>` is its
/// auth storage id (a provider id or `mcp:<server>`).
/// `bots.maxBots` (default 10) caps the owner's bot list, the bots a bot
/// spawns included.
/// `bots.secrets` holds the custom secrets' hosts and headers (their
/// values stay in the auth storage). `bots.selfPauseMinutes` (default
/// 10, `0` disables) is how long a bot's guest daemon stays idle before
/// it asks the relay to pause its sandbox; `bots.relay.url` names that
/// relay (unset turns the guest-side self-pause off), and
/// `bots.relay.token` is the credential the daemon registers the bot's
/// pause token with.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotsSettings {
    pub enabled: Option<bool>,
    pub github: Option<bool>,
    /// The owner's bot list size cap; kept raw so a malformed value never
    /// fails the whole settings file.
    pub max_bots: Option<serde_json::Value>,
    /// A [`BotGitIdentity`]; kept raw so a malformed value never fails
    /// the whole settings file.
    pub git_identity: Option<serde_json::Value>,
    pub inject: Option<std::collections::BTreeMap<String, bool>>,
    /// Custom secret name to [`BotSecretDef`], raw so a malformed value
    /// never fails the whole settings file.
    pub secrets: Option<serde_json::Value>,
}

/// One custom bot secret: the platform sets
/// `<header>: [<scheme> ]<value>` on the bots' HTTPS requests to `host`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotSecretDef {
    pub host: String,
    pub header: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
}

/// `bots.gitIdentity`: the git author name and email of every bot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotGitIdentity {
    pub name: String,
    pub email: String,
}

/// Wake-row routing mode for `agentInbox`:
/// - `auto` (default): buffer notices in the held, coalescing inbox store,
///   showing 1–2 items inline in the wake row (and marking them read) when
///   concurrency and arrival rate are low, and keeping wake rows summary-only
///   (`rlm.inbox.read()`) under large swarms (`>= swarmAgentThreshold`) or
///   rapid bursts (`>= burstThreshold` within `burstWindowMs`).
/// - `pull`: always keep wake rows summary-only so every notice waits for
///   `rlm.inbox.read()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentInboxMode {
    #[default]
    Auto,
    Pull,
}

/// `agentInbox` (the machine-notification inbox): enabled by default in
/// frequency-based `auto` mode. `enabled: false` is the kill switch that
/// restores direct notice-row steering. `reminderIntervalMs` (default
/// 10 minutes, `0` disables) repeats the waiting count while the inbox stays
/// unread. `idleDebounceMs` (default 5 s) is the window an idle agent's wake
/// waits to cover every notice that arrives in it. `successHoldMs` (default
/// 30 s) is how long a wake caused only by successful bash completions is held
/// before it delivers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInboxSettings {
    pub enabled: Option<bool>,
    pub reminder_interval_ms: Option<u64>,
    pub idle_debounce_ms: Option<u64>,
    pub success_hold_ms: Option<u64>,
    pub mode: Option<AgentInboxMode>,
    pub swarm_agent_threshold: Option<usize>,
    pub burst_threshold: Option<usize>,
    pub burst_window_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySettings {
    pub enabled: Option<bool>,
    pub notice_shown: Option<bool>,
    /// Local JSONL mirror at `<agentDir>/telemetry.jsonl` (default on:
    /// user-observable transparency).
    pub local_mirror: Option<bool>,
}

/// The default time limit for user `python_repl` cells: 60 seconds.
pub const DEFAULT_PYTHON_CELL_TIMEOUT_MS: u64 = 60_000;

/// The default `bots.maxBots`: the owner's bot list size cap.
pub const DEFAULT_BOTS_MAX_BOTS: usize = 10;

/// The default `bots.maxCpu`: the largest vCPU count a bot sandbox may
/// request (the platform's own ceiling is 16).
pub const DEFAULT_BOTS_MAX_CPU: u32 = 16;

/// The default `bots.maxMemoryGb`: the largest memory in GB a bot
/// sandbox may request.
pub const DEFAULT_BOTS_MAX_MEMORY_GB: u32 = 32;

/// The default inbox reminder repeat interval: 10 minutes.
pub const DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS: u64 = 600_000;

/// The default idle wake debounce window: 5 seconds.
pub const DEFAULT_AGENT_INBOX_IDLE_DEBOUNCE_MS: u64 = 5_000;

/// The default hold of a success-only idle wake: 30 seconds.
pub const DEFAULT_AGENT_INBOX_SUCCESS_HOLD_MS: u64 = 30_000;

/// Active-agent count at or above which `agentInbox` auto mode switches
/// from inline delivery to pull-mode coalesced inbox.
pub const DEFAULT_AGENT_INBOX_SWARM_AGENT_THRESHOLD: usize = 16;

/// Notice arrival count within `DEFAULT_AGENT_INBOX_BURST_WINDOW_MS` at or
/// above which `agentInbox` auto mode switches to pull-mode coalesced inbox.
pub const DEFAULT_AGENT_INBOX_BURST_THRESHOLD: usize = 4;

/// Sliding window (ms) for burst detection in `agentInbox` auto mode.
pub const DEFAULT_AGENT_INBOX_BURST_WINDOW_MS: u64 = 5_000;

/// The settings document: every known field optional; unknown keys preserved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub onboarding_shown: Option<bool>,
    pub onboarding_completed: Option<bool>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub subagent_default_model: Option<String>,
    pub update_channel: Option<UpdateChannel>,
    pub recent_models: Option<Vec<String>>,
    pub auxiliary_model: Option<String>,
    pub default_thinking_level: Option<ThinkingLevelSetting>,
    /// Default delegation effort (`subagentEffort`): the prompt layer a
    /// session gets when neither the CLI flag nor a spawn override set one.
    /// `None` keeps sessions without the knob entirely.
    pub default_subagent_effort: Option<pa_types::ai::SubagentEffort>,
    pub default_service_tier: Option<String>,
    pub rlm_max_depth: Option<u64>,
    /// `number | "off" | "none"`; raw JSON because the TS getter validates at access time.
    pub idle_eviction_minutes: Option<serde_json::Value>,
    pub transport: Option<TransportSetting>,
    pub steering_mode: Option<QueueModeSetting>,
    pub follow_up_mode: Option<QueueModeSetting>,
    pub theme: Option<String>,
    pub compaction: Option<CompactionSettings>,
    pub auto_refine: Option<AutoRefineSettings>,
    /// Master switch for harness creation and context loading; unset preserves enabled behavior.
    pub harness_refinements: Option<bool>,
    pub agent_traces: Option<AgentTracesSettings>,
    pub factory: Option<FactorySettings>,
    pub bots: Option<BotsSettings>,
    pub agent_inbox: Option<AgentInboxSettings>,
    pub telemetry: Option<TelemetrySettings>,
    pub branch_summary: Option<BranchSummarySettings>,
    pub retry: Option<RetrySettings>,
    pub provider_backup_model: Option<String>,
    /// Model ("provider/model-id" or a bare model id) that serves turns attaching images when the
    /// session model does not accept image input. Default: none - image turns on a text-only model
    /// fail with a configuration hint instead of silently dropping the images.
    pub image_model: Option<String>,
    /// The Decision API's model reference ("provider/model-id" or a bare
    /// id), resolved through the model registry exactly like `imageModel`.
    /// Unset (or unresolvable): the Decision API stays off.
    pub decision_model: Option<String>,
    /// Default wait budget for user `python_repl` cells, in milliseconds
    /// (default [`DEFAULT_PYTHON_CELL_TIMEOUT_MS`]; `0` disables). A cell
    /// outliving it auto-backgrounds: the call returns early, the cell
    /// keeps running, and its completion lands in the inbox (a full
    /// session row when it carries rich output). The model can pass a
    /// per-call `timeout` instead. Daemonless sessions never arm it.
    pub python_cell_timeout_ms: Option<u64>,
    /// Explicit override for `await bash(cmd)` inline wait window in
    /// milliseconds. When unset, the runtime scales dynamically from 30s
    /// (quiet) down to 1-10s under concurrent background jobs or subagents.
    pub bash_await_timeout_ms: Option<u64>,
    pub autonomous: Option<AutonomousSettings>,
    /// Custom shell that runs every kernel `bash()` and user-bash command as
    /// `<shell> -c <command>`: an absolute path to an existing executable,
    /// validated once at session start (a bad value fails session creation
    /// naming this setting). Only global settings can select this executable.
    pub shell_path: Option<String>,
    pub quiet_startup: Option<bool>,
    pub shell_command_prefix: Option<String>,
    pub npm_command: Option<Vec<String>>,
    /// Execution reads this from global settings only; project overrides are ignored.
    pub mcp_servers: Option<serde_json::Map<String, serde_json::Value>>,
    /// Extra local MCP service-catalog files (~-relative allowed), merged after the
    /// compiled built-ins; first source wins per id, and no bundled id can be shadowed.
    /// Read from global settings only, like executable MCP server configuration.
    pub mcp_catalog_sources: Option<Vec<String>>,
    pub packages: Option<Vec<serde_json::Value>>,
    pub skills: Option<Vec<String>>,
    pub prompts: Option<Vec<String>>,
    pub themes: Option<Vec<String>>,
    pub enable_skill_commands: Option<bool>,
    pub bundled_skills: Option<BundledSkillsSettings>,
    /// Read from global settings only, like the stored keys it selects between.
    pub web_search_provider: Option<WebSearchProvider>,
    pub enable_builtin_skills: Option<bool>,
    pub terminal: Option<TerminalSettings>,
    pub images: Option<ImageSettings>,
    /// Rust-only daemon-level model allowlist: a model outside fails loudly instead
    /// of resolving, with no fallback. `None` is unrestricted.
    pub allowed_models: Option<Vec<String>>,
    pub tree_filter_mode: Option<String>,
    /// `chatDetail`: the conversation-detail level Ctrl+O cycles and persists
    /// ("overview"/"details"/"all"); `None` reads as the `overview` startup level.
    pub chat_detail: Option<String>,
    /// `agentsViewDetail`: the agents-view row mode Ctrl+O cycles and persists
    /// ("concise"/"details"/"all"); `None` reads as `concise`.
    pub agents_view_detail: Option<String>,
    pub thinking_budgets: Option<ThinkingBudgetsSettings>,
    pub editor_padding_x: Option<u64>,
    pub autocomplete_max_visible: Option<u64>,
    pub show_hardware_cursor: Option<bool>,
    /// Typing `:name` in the prompt editor suggests matching emoji (unset means on).
    pub emoji_shortcodes: Option<bool>,
    pub markdown: Option<MarkdownSettings>,
    pub warnings: Option<WarningSettings>,
    /// Session storage can restore executable kernel state, so only global
    /// settings (or an explicit CLI/environment override) may select it.
    pub session_dir: Option<String>,
    /// Log per-request provider timing phases to the diagnostic log
    /// (unset means OFF, exactly the TS default).
    pub request_timing: Option<bool>,
    /// Unknown keys survive load/save round-trips (forward compatibility).
    #[serde(flatten, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
