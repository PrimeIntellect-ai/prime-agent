pub mod agent_messaging;
pub mod auto_refine_trigger;
pub mod auto_retry;
pub mod auxiliary_model;
pub mod bash_notices;
pub mod branch_summarization;
pub mod compact_session;
pub mod compaction;
pub mod compaction_exec;
pub mod compaction_trace;
pub mod compaction_utils;
pub mod decision_api;
pub mod engine;
pub mod error_classify;
pub mod factory_host;
pub mod goal_boundary;
pub mod goal_continuation;
pub mod goal_driver;
pub mod harness_digest;
pub mod headless;
pub mod host_requests;
mod image_gate;
pub mod image_model_routing;
pub mod inbox;
pub mod ipython_state;
pub mod late_sent_messages;
pub mod messages;
pub mod model_resolution_notice;
pub mod model_usage;
pub mod provider_adapter;
pub mod provider_failover;
pub mod provider_park;
pub mod provider_retry;
pub mod refine;
mod refinement_gate;
pub mod request_timing;
pub mod rlm_host;
pub mod rlm_notices;
pub mod runtime;
pub mod runtime_wiring;
pub mod semantic_edges;
pub mod session_commands;
pub mod session_events;
pub mod side_question;
pub mod skill_problems_notice;
pub mod skills_unavailable_notice;
pub mod slash_commands;
pub mod state_restore_notice;
pub mod swarm_board;
pub mod telemetry;
pub mod tool_bridge;
pub mod turn_boundary;
pub mod usage_store;

mod admission;
mod compaction_arms;
mod wiring;

use std::sync::Arc;

use pa_agent::agent::Agent;
use pa_agent::types::{AgentEvent, AgentMessage, ThinkingLevel};
use pa_types::session::AgentMessage as SessionAgentMessage;
use pa_types::session::FileEntry;

use crate::session::manager::{capture_git_context, SessionManager};
use crate::skills::PromptTemplate;
use slash_commands::{SessionSlashCommand, SlashCommandRegistry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingBehavior {
    Steer,
    FollowUp,
}

#[derive(Debug, PartialEq)]
pub enum PromptOutcome {
    Prompt,
    SessionCommand(SessionSlashCommand),
    Queued,
}

#[derive(Debug, Default)]
pub struct PromptOptions {
    pub streaming_behavior: Option<StreamingBehavior>,
    pub expand_prompt_templates: Option<bool>,
    pub queue_if_busy: bool,
    pub batch: Vec<PromptBatchRow>,
    pub return_after_accepted: bool,
}

#[derive(Debug, Clone)]
pub struct PromptBatchRow {
    pub text: String,
    pub images: Vec<pa_agent::types::ImageContent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrailingAssistantFilter {
    Any,
    ErrorOnly,
    /// The empty-reply recovery's post-rebuild drop: the failed reply
    /// settled with a clean `Stop`, so the post-compaction `ipython_state`
    /// notice trails it — the drop scans past trailing custom rows to the
    /// reply underneath and removes it while keeping the notice.
    AnyBehindCustom,
}

fn standard_message(message: &pa_agent::types::AgentMessage) -> Option<&pa_agent::types::Message> {
    let pa_agent::types::AgentMessage::Standard(message) = message else {
        return None;
    };
    Some(message)
}

pub struct AgentSession {
    agent: Arc<Agent>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    prompt_templates: Vec<PromptTemplate>,
    slash_commands: SlashCommandRegistry,
    harness_digest: Option<harness_digest::HarnessDigestContext>,
    digest_pending: std::sync::atomic::AtomicBool,
    compaction: std::sync::RwLock<compaction::CompactionSettings>,
    auxiliary_model: Option<auxiliary_model::AuxiliaryModelContext>,
    auto_refine_allowed: bool,
    refinement_settings: Option<crate::settings::SettingsManager>,
    auto_refine: refine::AutoRefineGates,
    compact_auto_refine: Arc<std::sync::Mutex<auto_refine_trigger::CompactAutoRefineState>>,
    kernel_state: Option<std::sync::Arc<dyn ipython_state::CompactionKernelProbe>>,
    pending_next_turn_rows: std::sync::Arc<std::sync::Mutex<Vec<pa_types::session::CustomMessage>>>,
    skills: Vec<crate::skills::Skill>,
    skill_telemetry: Option<std::sync::Arc<telemetry::SessionTelemetry>>,
    image_model_router: Option<image_model_routing::ImageModelRouter>,
    compaction_summary_sink: std::sync::Mutex<Option<compaction_exec::SummaryDeltaSink>>,
    compaction_flight: Arc<tokio::sync::Mutex<()>>,
    /// Refinement runs currently planning or committing (`refine.status`'s
    /// `in_flight`): every run holds its flight guard for its whole body.
    refinements_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    refinement_cancel: std::sync::Mutex<pa_agent::abort::AbortController>,
    semantic_edges: std::sync::Mutex<Option<std::sync::Arc<semantic_edges::SemanticEdgeRecorder>>>,
    side_question_stream_fn: std::sync::Mutex<Option<pa_agent::stream::StreamFn>>,
    agent_dir: Option<std::path::PathBuf>,
    usage_store: std::sync::Arc<dyn usage_store::UsageStore>,
}

impl AgentSession {
    /// # Errors
    ///
    /// Returns the underlying session-assembly error (see [`AgentSession::from_session_arc`]).
    pub async fn new(
        agent: Arc<Agent>,
        session: SessionManager,
        prompt_templates: Vec<PromptTemplate>,
    ) -> anyhow::Result<Self> {
        Self::from_session_arc(
            agent,
            Arc::new(tokio::sync::Mutex::new(session)),
            prompt_templates,
            None,
        )
        .await
    }

    /// # Errors
    ///
    /// Returns an error when subscribing the persistence listener fails or
    /// the initial session context cannot be read.
    #[allow(clippy::too_many_arguments)]
    pub async fn from_session_arc(
        agent: Arc<Agent>,
        session: Arc<tokio::sync::Mutex<SessionManager>>,
        prompt_templates: Vec<PromptTemplate>,
        harness_digest: Option<harness_digest::HarnessDigestContext>,
    ) -> anyhow::Result<Self> {
        let persistence = session.clone();
        let usage_store = std::sync::Arc::new(usage_store::SessionUsageStore(session.clone()));
        agent
            .subscribe(move |event, _signal| {
                let persistence = persistence.clone();
                Box::pin(async move {
                    persist_event(&persistence, event).await?;
                    Ok(())
                })
            })
            .await;
        let this = Self {
            agent,
            session,
            prompt_templates,
            slash_commands: SlashCommandRegistry::builtin(),
            harness_digest,
            digest_pending: std::sync::atomic::AtomicBool::new(false),
            compaction: std::sync::RwLock::new(compaction::CompactionSettings::default()),
            auxiliary_model: None,
            auto_refine_allowed: false,
            refinement_settings: None,
            auto_refine: refine::AutoRefineGates::default(),
            compact_auto_refine: Arc::default(),
            kernel_state: None,
            pending_next_turn_rows: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            skills: Vec::new(),
            skill_telemetry: None,
            image_model_router: None,
            compaction_summary_sink: std::sync::Mutex::new(None),
            semantic_edges: std::sync::Mutex::new(None),
            side_question_stream_fn: std::sync::Mutex::new(None),
            agent_dir: None,
            compaction_flight: Arc::new(tokio::sync::Mutex::new(())),
            refinements_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            refinement_cancel: std::sync::Mutex::default(),
            usage_store,
        };
        this.ensure_harness_digest_context().await?;
        Ok(this)
    }

    /// The underlying agent loop (steering, state, subscriptions).
    pub fn agent(&self) -> &Arc<Agent> {
        &self.agent
    }

    /// The kernel host handlers and the command executor reach the same
    /// session state as the loop.
    pub(crate) fn session_handle(&self) -> &Arc<tokio::sync::Mutex<SessionManager>> {
        &self.session
    }

    /// The persistence handle for host runtimes in other crates (the
    /// daemon's ACP transport records goal usage into it).
    pub fn shared_persistence(&self) -> Arc<tokio::sync::Mutex<SessionManager>> {
        self.session.clone()
    }

    /// Record one provider-retry episode's durable disclosure row (the ONE
    /// outcome line per episode, never model context — the daemon worker
    /// persists the same row). A failed disk write only logs: the retry
    /// episode's settle must not fail on the row.
    pub async fn record_provider_retry_outcome(&self, success: bool, attempts: u32, error: &str) {
        let row = messages::create_provider_retry_outcome_message(success, attempts, error);
        let persistence = self.shared_persistence();
        let mut manager = persistence.lock().await;
        let (_, write_error) = manager.append_custom_message_retained(
            &row.custom_type,
            row.content.clone(),
            row.display,
            row.details.clone(),
        );
        if let Some(error) = write_error {
            eprintln!("pa-core: provider retry outcome row not persisted: {error}");
        }
    }

    pub async fn session_id(&self) -> String {
        self.session.lock().await.get_session_id().to_string()
    }

    pub async fn restore_windowed_context(
        &self,
        window: crate::session::window::WindowedSessionStore,
    ) {
        let messages = {
            let mut session = self.session.lock().await;
            session.adopt_window(window);
            session.active_context().messages
        };
        self.agent
            .set_messages(
                messages
                    .iter()
                    .filter_map(session_message_to_loop)
                    .collect(),
            )
            .await;
    }

    pub async fn entries(&self) -> Vec<FileEntry> {
        self.session
            .lock()
            .await
            .retained_entries()
            .iter()
            .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
            .cloned()
            .collect()
    }

    /// # Errors
    ///
    /// Returns an error when the model cannot be converted to the loop wire
    /// shape, or when the model-change row cannot be persisted.
    pub async fn set_model(
        &self,
        model: &pa_types::ai::Model,
        provider: &str,
        model_id: &str,
    ) -> anyhow::Result<()> {
        let wire: pa_agent::types::Model = serde_json::from_value(
            serde_json::to_value(model).map_err(|error| anyhow::anyhow!(error.to_string()))?,
        )
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        self.agent.set_model(wire).await;
        let mut session = self.session.lock().await;
        session.append_model_change(provider, model_id)?;
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error when the model cannot be converted to the loop
    /// wire shape, or when the model-change row cannot be persisted.
    pub async fn set_model_and_thinking_level(
        &self,
        model: &pa_types::ai::Model,
        provider: &str,
        model_id: &str,
        thinking_level: ThinkingLevel,
    ) -> anyhow::Result<()> {
        let wire: pa_agent::types::Model = serde_json::from_value(
            serde_json::to_value(model).map_err(|error| anyhow::anyhow!(error.to_string()))?,
        )
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        self.agent
            .set_model_and_thinking_level(wire, thinking_level)
            .await;
        let mut session = self.session.lock().await;
        session.append_model_change(provider, model_id)?;
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error when the thinking-level change row cannot be persisted.
    pub async fn set_thinking_level(&self, level: ThinkingLevel) -> anyhow::Result<()> {
        self.agent.set_thinking_level(level).await;
        let mut session = self.session.lock().await;
        session.append_thinking_level_change(&format!("{level:?}").to_lowercase())?;
        Ok(())
    }
}

async fn persist_event(
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
    event: AgentEvent,
) -> std::io::Result<()> {
    match event {
        AgentEvent::MessageEnd { message, .. } => {
            let Some(session_message) = loop_message_to_session(&message) else {
                return Ok(());
            };
            let mut session = session.lock().await;
            let write_error = match session_message {
                SessionAgentMessage::Custom(custom) => {
                    session
                        .append_custom_message_retained(
                            &custom.custom_type,
                            custom.content.clone(),
                            custom.display,
                            custom.details.clone(),
                        )
                        .1
                }
                other => session.append_message_retained(other).1,
            };
            if let Some(error) = write_error {
                eprintln!("pa-core: message row not persisted: {error}");
            }
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            let result = session
                .lock()
                .await
                .append_tool_started(&tool_call_id, &tool_name, args);
            if let Err(error) = result {
                eprintln!("pa-core: tool_started row not persisted: {error}");
            }
        }
        AgentEvent::ToolExecutionProgress {
            tool_call_id,
            tool_name,
            elapsed_ms,
        } => {
            let result =
                session
                    .lock()
                    .await
                    .append_tool_progress(&tool_call_id, &tool_name, elapsed_ms);
            if let Err(error) = result {
                eprintln!("pa-core: tool_progress row not persisted: {error}");
            }
        }
        AgentEvent::AgentStart | AgentEvent::AgentEnd { .. } => {
            let cwd = {
                let session = session.lock().await;
                session
                    .is_persisted()
                    .then(|| session.get_cwd().to_path_buf())
            };
            let Some(cwd) = cwd else { return Ok(()) };
            let git = tokio::task::spawn_blocking(move || capture_git_context(&cwd)).await?;
            if let Some(git) = git {
                session.lock().await.record_git_state_if_changed(git);
            }
        }
        _ => {}
    }
    Ok(())
}

fn loop_message_to_session(message: &AgentMessage) -> Option<SessionAgentMessage> {
    match message {
        AgentMessage::Standard(inner) => {
            serde_json::from_value(serde_json::to_value(inner).ok()?).ok()
        }
        AgentMessage::Custom(_) => serde_json::from_value(serde_json::to_value(message).ok()?).ok(),
    }
}

fn user_prompt_message(text: &str, images: &[pa_agent::types::ImageContent]) -> AgentMessage {
    let mut parts = vec![pa_agent::types::UserPart::Text(
        pa_agent::types::TextContent {
            text: text.to_string(),
            text_signature: None,
        },
    )];
    for image in images {
        parts.push(pa_agent::types::UserPart::Image(image.clone()));
    }
    AgentMessage::Standard(pa_agent::types::Message::User(
        pa_agent::types::UserMessage {
            content: pa_agent::types::UserContent::Parts(parts),
            timestamp: now_millis() as i64,
        },
    ))
}

pub(crate) fn session_message_to_loop(message: &SessionAgentMessage) -> Option<AgentMessage> {
    serde_json::from_value(serde_json::to_value(message).ok()?).ok()
}

pub(crate) fn rebuilt_loop_messages(rebuilt: Vec<SessionAgentMessage>) -> Vec<AgentMessage> {
    rebuilt
        .into_iter()
        .filter_map(|message| session_message_to_loop(&message))
        .collect()
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod slash_session_tests;

#[cfg(test)]
mod compaction_outcome_tests;

#[cfg(test)]
mod compaction_unblocked_tests;

impl Drop for AgentSession {
    fn drop(&mut self) {
        self.refinement_cancel
            .get_mut()
            .expect("refinement cancellation lock")
            .abort();
    }
}
