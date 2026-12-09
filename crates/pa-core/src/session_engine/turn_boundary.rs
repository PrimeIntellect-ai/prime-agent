use std::sync::Arc;

use pa_agent::agent::Agent;
use pa_types::session::FileEntry;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::session::manager::SessionManager;

use pa_types::usage::{calculate_context_tokens, estimate_tokens, valid_assistant_usage};

use super::compact_session::{prepare_compaction, CompactSkip};
use super::engine::SessionEngine;

#[derive(Debug, Clone, PartialEq)]
pub struct PendingCompaction {
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingRefine {
    pub instructions: Option<String>,
    pub global: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub input: Vec<pa_types::ai::ModelInput>,
}

pub struct TurnBoundaryRuntime {
    pub agent: Arc<Agent>,
    pub session: Arc<Mutex<SessionManager>>,
    pub context_window: Option<u64>,
    pub model_info: ModelInfo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsage {
    pub tokens: Option<u64>,
    pub context_window: u64,
    pub percent: Option<f64>,
}

#[derive(Default)]
pub struct TurnBoundaryRequests {
    pub(super) refinement_settings: std::sync::OnceLock<crate::settings::SettingsManager>,
    runtime: std::sync::RwLock<Option<Arc<TurnBoundaryRuntime>>>,
    compaction: Mutex<Option<PendingCompaction>>,
    refine: Mutex<Option<PendingRefine>>,
    /// The assembled session's refinement-flight counter — the same Arc
    /// every `refine::run_refinement` holds its flight guard on. Bound
    /// once when the session assembles; an unset cell (a session that
    /// never assembled) answers `in_flight: false`.
    refinements_in_flight: std::sync::OnceLock<Arc<std::sync::atomic::AtomicUsize>>,
}

impl TurnBoundaryRequests {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bind(&self, runtime: TurnBoundaryRuntime) {
        let mut cell = self
            .runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cell.is_none() {
            *cell = Some(Arc::new(runtime));
        }
    }

    pub fn bound(&self) -> Option<Arc<TurnBoundaryRuntime>> {
        self.runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Bind the assembled session's refinement-flight counter (first bind
    /// wins): `refine.status` answers from the runs it counts.
    pub fn bind_refinements_in_flight(&self, in_flight: Arc<std::sync::atomic::AtomicUsize>) {
        let _ = self.refinements_in_flight.set(in_flight);
    }

    pub fn rebind_model_facts(&self, model_info: ModelInfo, context_window: Option<u64>) {
        let Some(current) = self.bound() else {
            return;
        };
        let updated = TurnBoundaryRuntime {
            agent: Arc::clone(&current.agent),
            session: Arc::clone(&current.session),
            context_window,
            model_info,
        };
        *self
            .runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(updated));
    }

    pub async fn take_compaction(&self) -> Option<PendingCompaction> {
        self.compaction.lock().await.take()
    }

    pub async fn schedule_compaction(&self, instructions: Option<String>) {
        let mut slot = self.compaction.lock().await;
        let merged = PendingCompaction {
            instructions: instructions.or_else(|| {
                slot.as_ref()
                    .and_then(|current| current.instructions.clone())
            }),
        };
        *slot = Some(merged);
    }

    pub async fn compaction_scheduled(&self) -> bool {
        self.compaction.lock().await.is_some()
    }

    pub async fn scheduled_compaction(&self) -> Option<PendingCompaction> {
        self.compaction.lock().await.clone()
    }

    pub async fn take_refine(&self) -> Option<PendingRefine> {
        self.refine.lock().await.take()
    }

    pub async fn schedule_refine(&self, pending: PendingRefine) {
        *self.refine.lock().await = Some(pending);
    }

    pub async fn clear_pending(&self) {
        *self.compaction.lock().await = None;
        *self.refine.lock().await = None;
    }

    pub async fn refine_pending(&self) -> bool {
        self.refine.lock().await.is_some()
    }

    pub fn register_model_info_handler(
        self: &Arc<Self>,
        handlers: &mut HostRequestHandlers,
        model_info: ModelInfo,
    ) {
        let requests = Arc::downgrade(self);
        handlers.register(
            "model.info",
            host_handler(move |_payload| {
                let requests = requests.clone();
                let model_info = model_info.clone();
                Box::pin(async move {
                    let model_info = requests
                        .upgrade()
                        .and_then(|requests| {
                            requests.bound().map(|runtime| runtime.model_info.clone())
                        })
                        .unwrap_or(model_info);
                    Ok(json!({
                        "id": model_info.id,
                        "provider": model_info.provider,
                        "input": model_info.input.iter().map(|input| match input {
                            pa_types::ai::ModelInput::Text => "text",
                            pa_types::ai::ModelInput::Image => "image",
                            pa_types::ai::ModelInput::Video => "video",
                        }).collect::<Vec<&str>>(),
                    }))
                })
            }),
        );
    }

    pub fn register_compact_handlers(
        self: &Arc<Self>,
        handlers: &mut HostRequestHandlers,
        keep_recent_tokens: u64,
    ) {
        let requests = Arc::downgrade(self);
        handlers.register(
            "compact.status",
            host_handler(move |_payload| {
                let requests = requests.clone();
                Box::pin(async move {
                    let Some(requests) = requests.upgrade() else {
                        return Err(anyhow::anyhow!(
                            "the session ended before the request could be served"
                        ));
                    };
                    let usage = match requests.bound() {
                        Some(runtime) => {
                            let entries = runtime.session.lock().await.retained_entries().to_vec();
                            context_usage(&entries, runtime.context_window)
                        }
                        None => None,
                    };
                    let scheduled = requests.compaction_scheduled().await;
                    let (tokens, window, percent) = match usage {
                        Some(usage) => (
                            usage.tokens.map_or(Value::Null, Value::from),
                            Value::from(usage.context_window),
                            usage.percent.map_or(Value::Null, Value::from),
                        ),
                        None => (Value::Null, Value::Null, Value::Null),
                    };
                    Ok(json!({
                        "tokens": tokens,
                        "context_window": window,
                        "percent": percent,
                        "scheduled": scheduled,
                    }))
                })
            }),
        );
        let requests = Arc::downgrade(self);
        handlers.register(
            "compact.run",
            host_handler(move |payload| {
                let requests = requests.clone();
                Box::pin(async move {
                    let Some(requests) = requests.upgrade() else {
                        return Err(anyhow::anyhow!("the session ended before the request could be served"));
                    };
                    let instructions = string_field(
                        &payload.data,
                        "instructions",
                        "compact.run instructions must be a string when provided",
                    )?;
                    let Some(runtime) = requests.bound() else {
                        return Ok(no_active_turn(
                            "no active turn; compaction can only be requested while a turn is running",
                        ));
                    };
                    let state = runtime.agent.state().await;
                    if !state.is_streaming {
                        return Ok(no_active_turn(
                            "no active turn; compaction can only be requested while a turn is running",
                        ));
                    }
                    let entries = runtime.session.lock().await.retained_entries().to_vec();
                    if let Some(reason) =
                        compaction_request_skip_reason(&entries, keep_recent_tokens)
                    {
                        return Ok(json!({ "scheduled": false, "reason": reason }));
                    }
                    requests.schedule_compaction(instructions).await;
                    Ok(json!({
                        "scheduled": true,
                        "note": "Compaction runs when the current turn ends; you resume automatically afterwards. Continue working normally.",
                    }))
                })
            }),
        );
    }

    pub fn register_refine_handlers(self: &Arc<Self>, handlers: &mut HostRequestHandlers) {
        let requests = Arc::downgrade(self);
        handlers.register(
            "refine.status",
            host_handler(move |_payload| {
                let requests = requests.clone();
                Box::pin(async move {
                    let Some(requests) = requests.upgrade() else {
                        return Err(anyhow::anyhow!(
                            "the session ended before the request could be served"
                        ));
                    };
                    let pending = requests.refine_pending().await;
                    let in_flight = requests
                        .refinements_in_flight
                        .get()
                        .is_some_and(|in_flight| {
                            in_flight.load(std::sync::atomic::Ordering::Acquire) > 0
                        });
                    Ok(json!({ "pending": pending, "in_flight": in_flight }))
                })
            }),
        );
        let requests = Arc::downgrade(self);
        handlers.register(
            "refine.run",
            host_handler(move |payload| {
                let requests = requests.clone();
                Box::pin(async move {
                    let Some(requests) = requests.upgrade() else {
                        return Err(anyhow::anyhow!("the session ended before the request could be served"));
                    };
                    let instructions = string_field(
                        &payload.data,
                        "instructions",
                        "refine.run instructions must be a string when provided",
                    )?;
                    let global = match payload.data.get("global") {
                        None | Some(Value::Null) => None,
                        Some(Value::Bool(value)) => Some(*value),
                        Some(_) => anyhow::bail!(
                            "refine.run global must be a boolean when provided"
                        ),
                    };
                    let Some(runtime) = requests.bound() else {
                        return Ok(no_active_turn(
                            "no active turn; refine can only be requested while a turn is running",
                        ));
                    };
                    let state = runtime.agent.state().await;
                    if !state.is_streaming {
                        return Ok(no_active_turn(
                            "no active turn; refine can only be requested while a turn is running",
                        ));
                    }
                    let gate_requests = Arc::clone(&requests);
                    if !tokio::task::spawn_blocking(move || {
                        super::refinement_gate::enabled(gate_requests.refinement_settings.get())
                    }).await? {
                        return Ok(no_active_turn("Harness refinements are disabled in /settings"));
                    }
                    let mut slot = requests.refine.lock().await;
                    let merged = match slot.as_ref() {
                        Some(current) => PendingRefine {
                            instructions: instructions
                                .or_else(|| current.instructions.clone()),
                            global: global.unwrap_or(current.global),
                        },
                        None => PendingRefine {
                            instructions,
                            global: global.unwrap_or(false),
                        },
                    };
                    *slot = Some(merged);
                    Ok(json!({
                        "scheduled": true,
                        "note": "Refinement runs when the current turn ends; applied edits are appended to your context as a refinement notice and you resume automatically. Continue working normally.",
                    }))
                })
            }),
        );
    }
}

impl SessionEngine {
    pub async fn consume_pending_compaction(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        abort: Option<&pa_agent::abort::AbortSignal>,
    ) -> Option<anyhow::Result<super::compact_session::CompactOutcome>> {
        let pending = self.turn_boundary.take_compaction().await?;
        Some(
            self.session
                .compact(pending.instructions.as_deref(), model, api_key, abort)
                .await,
        )
    }

    /// Start a pending model-requested refinement without waiting on planning or
    /// its idle-boundary commit. The host owns only completion reporting.
    pub async fn start_pending_refinement(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
    ) -> Option<tokio::task::JoinHandle<anyhow::Result<super::refine::CommittedRefinement>>> {
        let pending = self.turn_boundary.take_refine().await?;
        Some(self.session.start_refinement(
            super::refine::RefineOptions {
                global: pending.global,
                instructions: pending.instructions,
                rollback_id: None,
            },
            super::refine::RefinementSource::SelfRefine,
            model.clone(),
            api_key,
        ))
    }
}

fn string_field(data: &Value, key: &str, error: &'static str) -> anyhow::Result<Option<String>> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => anyhow::bail!("{error}"),
    }
}

fn no_active_turn(reason: &'static str) -> Value {
    json!({ "scheduled": false, "reason": reason })
}

fn compaction_request_skip_reason(
    entries: &[FileEntry],
    keep_recent_tokens: u64,
) -> Option<&'static str> {
    prepare_compaction(entries, keep_recent_tokens)
        .err()
        .map(CompactSkip::request_reason)
}

/// # Panics
///
/// The `expect` on the anchoring usage cannot fire: the index came from a
/// search restricted to messages with a valid usage.
pub fn context_usage(entries: &[FileEntry], context_window: Option<u64>) -> Option<ContextUsage> {
    let context_window = context_window.filter(|window| *window > 0)?;

    if let Some(compaction_index) = entries
        .iter()
        .rposition(|entry| matches!(entry, FileEntry::Compaction { .. }))
    {
        let post_compaction_usage = entries[compaction_index + 1..]
            .iter()
            .filter_map(message_value)
            .find_map(|message| valid_assistant_usage(&message));
        let usable =
            post_compaction_usage.is_some_and(|usage| calculate_context_tokens(&usage) > 0);
        if !usable {
            return Some(ContextUsage {
                tokens: None,
                context_window,
                percent: None,
            });
        }
    }

    let messages: Vec<Value> = entries.iter().filter_map(message_value).collect();
    let mut tokens = 0u64;
    match messages
        .iter()
        .rposition(|message| valid_assistant_usage(message).is_some())
    {
        Some(last_usage_index) => {
            let usage = valid_assistant_usage(&messages[last_usage_index]).expect("checked");
            tokens += calculate_context_tokens(&usage);
            tokens += messages[last_usage_index + 1..]
                .iter()
                .map(estimate_tokens)
                .sum::<u64>();
        }
        None => {
            tokens += messages.iter().map(estimate_tokens).sum::<u64>();
        }
    }
    let percent = tokens as f64 / context_window as f64 * 100.0;
    Some(ContextUsage {
        tokens: Some(tokens),
        context_window,
        percent: Some(percent),
    })
}

fn message_value(entry: &FileEntry) -> Option<Value> {
    match entry {
        FileEntry::Message { message, .. } => serde_json::to_value(message).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
