//! Interactive agent session over the daemon: attach to a live session, send prompts, render
//! streamed assistant output, and switch sessions. The session loop keeps running in the daemon
//! worker, so closing the UI detaches instead of stopping the session. Two UI sources drive the
//! same loop: a crossterm terminal and a headless plan (the verifier seam: the identical path
//! without a TTY).

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};

use crate::daemon_client::DaemonClient;
use crate::daemon_client::DaemonClientEvent;
use crate::daemon_reconnect::RecoveryKind;
use crate::exit_guard::ExitGuard;
use crate::keybindings::KeybindingsManager;
use crate::session_ui::SessionUi;
use crate::view::AgentView;

mod onboarding;

use onboarding::{run_onboarding_phase, PaneDrive};

mod headless;

use headless::HeadlessSettle;

mod render;

pub use headless::{HeadlessPlan, HeadlessStep, UiMode};
pub use onboarding::{ModelReadiness, OnboardingSink, OnboardingTask};
pub(crate) use render::write_flush_rows;
use render::{
    apply_startup_chrome, check_tmux_keyboard_setup, spawn_session_reader, Renderer,
    TerminalHandoff,
};

pub(crate) mod reconnect;

use reconnect::{
    Connection, ConnectionEffect, ConnectionEvent, ReconnectConnect,
    SESSION_RECONNECT_ATTEMPT_TIMEOUT_S,
};
#[cfg(test)]
use reconnect::{ReconnectLoop, DAEMON_SHUTDOWN_RECONNECT_WINDOW, SHUTDOWN_RECONNECT_RETRY};

mod run;

pub use run::{run_interactive, run_interactive_agents_view_open, run_interactive_origin_open};

use crossterm::event::KeyEvent;
use crossterm::terminal;
use ratatui::Terminal;
use tokio::sync::mpsc;

#[cfg(test)]
pub(crate) mod tests;

/// Startup create resources and optional explicit session id for CLI-driven
/// interactive launches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionCreateSeed {
    pub session_id: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub skills: Vec<String>,
    pub no_skills: bool,
    pub no_context_files: bool,
}

/// Which session the interactive run opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelection {
    New,
    NewWithSeed(SessionCreateSeed),
    /// Create a fresh session bound under a parent session (the scoped
    /// agents view's new action): the create records `parent_session_file`
    /// as the session's `parentSessionPath` and runs it at `rlm_depth`
    /// (one below the parent), so every roster surface nests it under the
    /// parent.
    NewChild {
        parent_session_file: PathBuf,
        rlm_depth: u32,
    },
    /// Attach an existing live session by active session id.
    Attach(String),
    Resume(PathBuf),
}

impl SessionSelection {
    /// How a roster summary opens: attach its live runtime
    /// (`activeSessionId`), else resume its saved file (`sessionFile`);
    /// `None` when it has neither.
    pub(crate) fn open_summary(summary: &Value) -> Option<Self> {
        let field = |name: &str| {
            summary
                .get(name)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        field("activeSessionId")
            .map(|active| Self::Attach(active.to_string()))
            .or_else(|| field("sessionFile").map(|file| Self::Resume(PathBuf::from(file))))
    }
}

/// The session panel an agents-view activity line mounts when its session opens; the panel's close
/// returns to the agents view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPanel {
    /// The Bash panel, on `shell_id`'s row when a persistent shell row opened it.
    Shells { shell_id: Option<String> },
    /// The factory page, on `row` when a return from a state's session reopened it; `node`
    /// remounts the node view (a return from a node's child session reopens the node it
    /// jumped from, on the instance it had selected).
    FactoryRuns {
        row: Option<crate::factory_view::FactoryRow>,
        node: Option<crate::factory_view::node::NodeTarget>,
    },
}

/// The page that requested a session (the factory page's state open): leaving the requested
/// session reopens the requesting session with this panel mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionOrigin {
    pub panel: SessionPanel,
    /// The panel's close returns to the agents view (an agents-view activity line mounted it),
    /// not to the chat.
    pub closes_to_agents_view: bool,
}

/// Cap on the exit-path telemetry flush (the `tui exit` event's bound):
/// the analytics sink alone allows up to 1.5s, so an exit-path event is
/// dropped rather than awaited past the exit-within-1s contract. The
/// interactive loop and the composition root's exit paths share this one
/// bound.
pub const TELEMETRY_EXIT_TIMEOUT_MS: u64 = 500;

/// The activity poll cadence (`ACTIVITY_POLL_INTERVAL` in pa-types):
/// the one shared constant every TUI activity poll fires at, which the
/// daemon's factory live-freshness bound derives from.
pub(crate) use pa_types::daemon::ACTIVITY_POLL_INTERVAL;

/// Explicit model selection carried into every `create` config: the CLI
/// `--provider`/`--model`/`--api-key`/`--thinking` flags, authoritative end-to-end — the
/// daemon worker resolves its session model and thinking level from this selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSelection {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    /// The requested thinking level (`--thinking`); the worker clamps it to the supported levels.
    pub thinking: Option<pa_types::ai::ModelThinkingLevel>,
    /// The requested delegation effort (`--subagent-effort`); the worker
    /// layers it into the session prompt and seeds child inheritance.
    pub subagent_effort: Option<pa_types::ai::SubagentEffort>,
}

/// Adoption telemetry for interactive-view interactions: the composition
/// root counts them and reports the counters with `tui exit` (plus `agent
/// command used` per command). pa-tui stays pa-types-only, so the
/// composition root implements this against the telemetry client.
/// The seam is object-safe (held as `Arc<dyn InteractionTelemetry>` in the
/// options and session UI), so the async methods return boxed futures with an
/// explicit `Send` bound instead of RPITIT.
pub trait InteractionTelemetry: Send + Sync {
    /// The first scroll action of a run: `action` is a transcript key or overlay wheel action.
    fn scroll_used(
        &self,
        action: &'static str,
        resumed_following: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The run's first selection copy (`tui selection used`): `lines` is the copy's line count.
    fn selection_used(&self, lines: usize) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The run's first click-driven interaction (`tui click used`): `surface` is `transcript` /
    /// `editor` / `picker`.
    fn click_used(&self, surface: &'static str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A builtin command was submitted (`agent command used`): `command`
    /// is the canonical name (`model`, `compact`, ...), client and session
    /// commands alike (TS `captureAgentCommandUsed`).
    fn command_used(&self, command: &'static str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A user-visible feature attempt's observed outcome (the
    /// `feature_<name>_<outcome>_count` counters): `feature` is the fixed feature name
    /// (`model`, `effort`, `new`, `resume`, `fork`, `clone`, `tree`,
    /// `login`, `logout`, `goal`, ...), `outcome` the #2117 vocabulary
    /// (`initiated` for an open-picker dispatch, `completed`/`failed`/
    /// `canceled` for direct-action results). The duration is the
    /// observed handling time when the seam measured one.
    fn feature_outcome(
        &self,
        feature: &'static str,
        outcome: &'static str,
        duration_ms: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// One input lifecycle observation (the `input_<stage>_*` counters): the
    /// submission's id (a fresh uuid per submit) and the observed stage
    /// (`queued` / `dispatch` / `rejected`), with the duration since the
    /// submit was accepted.
    fn input_stage(
        &self,
        input_id: String,
        stage: &'static str,
        outcome: &'static str,
        duration_ms: u64,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// How the client run ended: `reason` is `ctrl_c_twice` / `ctrl_d` / `session_request` /
    /// `daemon_closed`, with whether a turn was still active at exit.
    fn client_exit(
        &self,
        reason: &'static str,
        turn_active: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The subagent summary line opened the scoped agents view (`tui subagents open`):
    /// `children_total` is the live descendant count at open time.
    fn subagents_view_opened(
        &self,
        children_total: u64,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The scoped agents view's new action created a session under the
    /// scope root (`tui agents new scoped`): `depth` is the new session's
    /// RLM depth.
    fn scoped_agent_created(&self, depth: u32) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// An actionable activity group was opened; never includes command or goal text.
    fn activity_opened(&self, kind: &'static str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A menu surface opened (event `tui menu opened`): `menu` names the surface (`model`,
    /// `mcp`, `settings`, or a read-only info panel command), `source` how it opened (`command`,
    /// `tab`, `shortcut`).
    fn menu_opened(
        &self,
        menu: &'static str,
        source: &'static str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// An image was pasted into the editor from the clipboard (event `tui image pasted`);
    /// `mime_type` is the attachment's sniffed format.
    fn image_pasted(&self, mime_type: &str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A submission parked in the follow-up queue behind a running turn: `lane` is `steering`
    /// (Enter) / `follow_up` (the follow-up key); `steering_mode` is the session's queue delivery
    /// mode (TS `steeringMode`: `all` = batched at the boundary, `one-at-a-time` = one steer per
    /// turn).
    fn queued_input(
        &self,
        lane: &'static str,
        steering_mode: String,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A parked message was edited through the queue browse (event `tui queue edited`): `action`
    /// is `select` / `edit` (empty text deletes) / `delete` / `reorder`. Never carries the
    /// message text.
    fn queue_edited(&self, action: &'static str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The run's first `app.suspend` cycle (`tui suspend used`): `outcome` is `resumed` (the
    /// SIGCONT continuation restored the terminal) / `failed`.
    fn suspend_used(&self, outcome: &'static str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The terminal enhanced-key modes settled (`tui enhanced keys`): `kitty` /
    /// `modify_other_keys` report the established combination.
    fn enhanced_keys(
        &self,
        kitty: bool,
        modify_other_keys: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The terminal hyperlink (OSC 8) capability resolved for the run (event `tui hyperlinks`):
    /// `enabled` reports whether clickable link rendering is active.
    fn hyperlinks_active(&self, enabled: bool) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The `!`/`!!` bash shortcut ran a command from the chat view (event `tui bash shortcut
    /// used`): `excluded` is the `!!` variant, and `side_conversation` marks a run inside a
    /// side-question pane.
    fn bash_shortcut_used(
        &self,
        excluded: bool,
        side_conversation: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A dispatched bang run settled (event `tui bash bang executed`): `duration_bucket` is
    /// `lt_5s` / `5_to_30s` / `30s_plus` / `unknown`, `exit_class` is `zero` / `nonzero` /
    /// `cancelled` / `failed` / `unknown` — primitives only.
    fn bash_bang_executed(
        &self,
        duration_bucket: &'static str,
        exit_class: &'static str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A prompt-stash transition (`tui prompt stash`): `action` is `agents_view` /
    /// `session_switch` (a draft stashed on the way out) or `restored`; `had_images` reports
    /// whether the draft carried pasted images.
    fn prompt_stash(
        &self,
        action: &'static str,
        had_images: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// The external editor ran (`tui external editor used`): `outcome` is `applied` (the saved
    /// text replaced the draft), `unchanged` (the editor exited non-zero, the draft kept),
    /// `failed` (an IO/spawn failure), or `no_editor` (neither `$VISUAL` nor `$EDITOR` is set).
    fn external_editor_used(
        &self,
        outcome: &'static str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// An agents-view action ran. Actions include `detail_cycled`, `renamed`, and
    /// `content_search` (ctrl+g switched the search to message text). Only adoption counts are
    /// recorded.
    fn agents_view_action(
        &self,
        action: &'static str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// One live ipython result whose collapsed card renders as bash
    /// (event `tui ipython bash rendered`): the executed `bash()` line share
    /// of the cell and the command count — primitives only, never command
    /// text.
    fn ipython_bash_rendered(
        &self,
        bash_lines: usize,
        cell_lines: usize,
        count: usize,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A tool call started executing with a live timer; counted on `tui exit`.
    fn live_tool_timer_started(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Options for one interactive run. `Debug` skips the telemetry handle (the trait object is not
/// `Debug`).
#[derive(Clone)]
pub struct InteractiveOptions {
    pub socket_path: PathBuf,
    pub cwd: PathBuf,
    /// The model catalog for the `/model` picker (a startup snapshot resolved by the
    /// composition root; the daemon's `get_model_catalog` refresh replaces it once it lands).
    pub model_catalog: Vec<pa_types::ai::Model>,
    /// Providers with configured auth for the picker's sign-in marking.
    pub model_configured_providers: std::collections::HashSet<String>,
    /// The settings recent-model list (`provider/id` keys, newest first).
    pub model_recent_models: Vec<String>,
    /// The settings default thinking level (the picker's effort seed for non-reasoning models).
    pub default_thinking_level: Option<String>,
    /// Persistence directory for new sessions (defaults to the daemon's sessions dir when `None`).
    pub session_dir: Option<PathBuf>,
    /// Scripted faux-engine script path. Verification seam only; the product never sets it.
    pub script_path: Option<PathBuf>,
    /// Model flags to carry into the create config.
    pub model_selection: ModelSelection,
    /// Create without a session file (`--no-session`).
    pub no_session: bool,
    pub session: SessionSelection,
    /// Prompt sent immediately after attach (CLI message arguments).
    pub initial_message: Option<String>,
    /// The `terminal.showImages` setting, default true: whether image blocks render their
    /// metadata rows or the `[Image: ...]` placeholders.
    pub show_images: bool,
    /// The `terminal.fullscreenMouse` setting, default true: whether the fullscreen surface
    /// enables SGR mouse tracking and wheel-scrolls the transcript.
    pub fullscreen_mouse: bool,
    pub theme: String,
    /// The chat markdown fenced-code indent (`markdown.codeBlockIndent`, default two spaces).
    pub code_block_indent: String,
    /// `markdown.mermaid` (`off`/`final`/`streaming`, default `streaming`):
    /// the chat markdown mermaid rendering mode the assistant text blocks
    /// render under on startup/attach.
    pub mermaid_mode: crate::markdown::MermaidMode,
    /// The `/tree` selector's initial filter mode (the `treeFilterMode` setting, default view).
    pub tree_filter_mode: String,
    /// The `branchSummary.skipPrompt` setting: `/tree` navigation skips the "Summarize branch?"
    /// question and navigates with no summary.
    pub branch_summary_skip_prompt: bool,
    /// Product version for the brand splash.
    pub version: String,
    /// Run the first-run onboarding flow before the session screen.
    pub onboarding: Option<OnboardingTask>,
    /// Telemetry opt-out: `Some(true)` only when the invocation disabled telemetry; carried on
    /// create/attach so the daemon worker installs no telemetry subscriber.
    pub telemetry_disabled: Option<bool>,
    /// MCP connect flows opened from the `/mcp` view, provided by the composition root;
    /// `None` reports the commands as unavailable.
    pub client_auth: Option<crate::client_auth::ClientAuthCommandsHandle>,
    /// `/traces`: the settings + credential state the composition root owns (the trace upload
    /// subsystem stays unported); `None` reports the command as unavailable.
    pub traces: Option<crate::traces::TracesCommandsHandle>,
    /// `/login` + `/logout`: the provider auth flows the composition root owns (credential
    /// storage, OAuth, the provider catalog); `None` reports the commands as unavailable.
    pub provider_auth: Option<crate::provider_auth::ProviderAuthCommandsHandle>,
    /// `/update`: the CLI child runner + the post-update relaunch the composition root owns;
    /// `None` reports the command as unavailable.
    pub update_commands: Option<crate::update_command::UpdateCommandsHandle>,
    /// Adoption telemetry for the interactive view; `None` drops events.
    pub telemetry: Option<std::sync::Arc<dyn InteractionTelemetry>>,
    /// The effective keybindings (defaults merged with the user's `keybindings.json`, loaded by the
    /// composition root): every hint and key handler renders and dispatches through this set.
    pub keybindings: KeybindingsManager,
    /// The client-owned prompt stash store shared across the chat views of this TUI process: a
    /// draft left behind on a session switch returns when the session's chat reopens; the
    /// composition root owns one store per process, so the agents-view loop keeps every stashed
    /// draft.
    pub prompt_stash: std::sync::Arc<std::sync::Mutex<crate::prompt_stash::PromptStashStore>>,
    /// The attached session's persisted RLM depth: the agents view passes it when it opens a
    /// row, and a subagent session renders its `depth N` tray label.
    pub session_rlm_depth: Option<u32>,
    /// Whether the opened session had direct children (TS `sessionHasChildren`).
    pub session_has_children: bool,
    /// The agents view handed the pane back from the dock's scoped panel (`scope_back`): the
    /// reopened chat starts with the dock focused on the panel's own group, instead of the prompt
    /// bar.
    pub restore_dock_focus: bool,
    /// The client-process settings the interactive commands read and persist (`/settings`,
    /// `/fullscreen`); `None` reports the commands' persistence as unavailable.
    pub client_settings: Option<std::sync::Arc<dyn crate::client_settings::ClientSettings>>,
}

// The opaque service handles have no Debug surface; the launch-config rows above are the debug
// surface.
#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for InteractiveOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteractiveOptions")
            .field("socket_path", &self.socket_path)
            .field("cwd", &self.cwd)
            .field("session_dir", &self.session_dir)
            .field("script_path", &self.script_path)
            .field("model_selection", &self.model_selection)
            .field("model_catalog", &self.model_catalog)
            .field("no_session", &self.no_session)
            .field("session", &self.session)
            .field("initial_message", &self.initial_message)
            .field("theme", &self.theme)
            .field("code_block_indent", &self.code_block_indent)
            .field("mermaid_mode", &self.mermaid_mode)
            .field("version", &self.version)
            .field("onboarding", &self.onboarding)
            .field("telemetry_disabled", &self.telemetry_disabled)
            .field("fullscreen_mouse", &self.fullscreen_mouse)
            .field("client_auth", &self.client_auth)
            .field("keybindings", &self.keybindings.get_effective_config())
            .finish()
    }
}

impl InteractiveOptions {
    /// The `create` config carried on every new-session request (the agents view
    /// reuses it as the base of a resume's config).
    #[must_use]
    pub fn create_config(&self) -> Value {
        // `executionMode` is the telemetry execution mode the daemon
        // worker stamps on the session's events (TS main.ts
        // `executionMode: appMode`).
        let mut config = json!({
            "cwd": self.cwd.display().to_string(),
            "executionMode": "interactive",
        });
        if let Some(session_dir) = &self.session_dir {
            config["sessionDir"] = json!(session_dir.display().to_string());
        }
        if let Some(script) = &self.script_path {
            config["script"] = json!(script.display().to_string());
        }
        if let Some(provider) = &self.model_selection.provider {
            config["provider"] = json!(provider);
        }
        if let Some(model) = &self.model_selection.model {
            config["model"] = json!(model);
        }
        if let Some(api_key) = &self.model_selection.api_key {
            config["apiKey"] = json!(api_key);
        }
        if let Some(thinking) = self.model_selection.thinking {
            config["thinking"] = json!(thinking.wire_name());
        }
        if let Some(effort) = self.model_selection.subagent_effort {
            config["subagentEffort"] = json!(effort.wire_name());
        }
        // `telemetryDisabled` rides the runtime config: a resume's create reads it back.
        if self.telemetry_disabled == Some(true) {
            config["telemetryDisabled"] = json!(true);
        }
        if let SessionSelection::NewWithSeed(seed) = &self.session {
            if let Some(session_id) = &seed.session_id {
                config["sessionId"] = json!(session_id);
            }
            if let Some(system_prompt) = &seed.system_prompt {
                config["systemPrompt"] = json!(system_prompt);
            }
            if !seed.append_system_prompt.is_empty() {
                config["appendSystemPrompt"] = json!(seed.append_system_prompt);
            }
            if !seed.skills.is_empty() {
                config["skills"] = json!(seed.skills);
            }
            if seed.no_skills {
                config["noSkills"] = json!(true);
            }
            if seed.no_context_files {
                config["noContextFiles"] = json!(true);
            }
        }
        if let SessionSelection::NewChild {
            parent_session_file,
            rlm_depth,
        } = &self.session
        {
            config["parentSessionPath"] = json!(parent_session_file.to_string_lossy());
            config["rlmDepth"] = json!(rlm_depth);
        }
        config
    }
}

/// Result of an interactive run: session identity plus, in headless mode, the rendered frames.
#[derive(Debug, Clone, Default)]
pub struct InteractiveOutcome {
    pub active_session_id: String,
    pub session_id: String,
    /// The resume-hint line (a resumable, flushed session), for the composition root to print
    /// after the terminal is restored.
    pub resume_hint: Option<String>,
    pub last_assistant_text: Option<String>,
    pub frames: Vec<String>,
    /// OSC 52 clipboard sequences emitted during the run (headless capture only; terminal
    /// runs write them to stdout directly).
    pub clipboard_emissions: Vec<String>,
    /// `/resume` requested the agents view next (return-to-session flow).
    pub return_to_agents_view: bool,
    /// The subagent summary line opened the agents view scoped to this session's subtree;
    /// `None` with `return_to_agents_view` means the plain view.
    pub agents_view_scope: Option<crate::agents_view::AgentsViewScope>,
    /// `/resume <selector>` requested this session next.
    pub selection_request: Option<SessionSelection>,
    /// The requested session's RLM depth, when the requester read it from the roster.
    pub selection_rlm_depth: Option<u32>,
    /// Where leaving the requested session returns (see [`SelectionOrigin`]); `None` returns to
    /// the agents view.
    pub selection_origin: Option<SelectionOrigin>,
    /// Texts copied out by finished mouse selections (headless runs have no terminal for
    /// OSC 52; the verifiers read these).
    pub copies: Vec<String>,
    /// Links opened by mouse clicks (headless runs have no terminal to hand a browser to;
    /// the verifiers read these).
    pub opened_urls: Vec<String>,
    /// A startup attach failed on a session that is truly gone: the run hands off to the
    /// agents view and this notice seeds the view's status line.
    pub agents_view_notice: Option<String>,
    /// The startup attach was refused because its session no longer runs (stopped or
    /// deleted), unlike a transient timeout or other refusal.
    pub attach_target_gone: bool,
    /// How many first-draw windows this run served from an adopted cross-view layout handoff
    /// (`view::handoff`): the re-entry's frames are byte-identical either way, so a zero here
    /// is the re-render and a nonzero is the reuse.
    pub handoff_seeds: u32,
}

/// Inputs consumed by the UI loop. Terminal keys arrive one event at a time; headless steps
/// arrive as whole submissions.
enum UiInput {
    Key(KeyEvent),
    Paste(String),
    /// A decoded mouse report (wheel turns; other reports are consumed at the source).
    Mouse(crate::mouse::MouseEvent),
    Submit(String),
    /// The headless `SubmitAndSettle` step (see [`HeadlessStep`]).
    SubmitAndSettle {
        text: String,
        timeout_ms: u64,
    },
    /// One materialized input-idle tick (the headless `SettleIdle` step).
    SettleIdle,
    /// The end of one terminal write ([`crate::input::ReaderInput::ChunkEnd`]).
    InputChunkEnd,
    WaitIdle {
        timeout_ms: u64,
    },
    WaitRender {
        needle: String,
        timeout_ms: u64,
    },
    WaitGone {
        needle: String,
        timeout_ms: u64,
    },
    ScrollTop,
    Timestamp(std::sync::mpsc::Sender<(Instant, usize)>),
    Resize,
    HeadlessDone,
}
