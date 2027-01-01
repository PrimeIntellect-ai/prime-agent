//! The Decision API child engine (`rlm.spawn kind="decision"`): a spawned
//! session whose every message is one decision request, answered by a
//! single decision model call — the registry-resolved
//! `decisionModel` model (resolved once at engine start)
//! over the shared decision path (`pa_core::session_engine::decision_api`).
//! Each answer returns to the parent as a tagged
//! `decision_api.decision` message (the parent's goal rides the
//! request's `state`, the only guidance channel the model reads).

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::anyhow;
use serde_json::{json, Value};

use crate::agent_messaging::{FamilyIdentity, LinkAgentMessageController};
use crate::async_safe_runtime::AsyncSafeRuntime;
use crate::engine::{
    AssistantSnapshot, BranchSummaryOutcome, BranchSummaryRequest, CompactionOutcome,
    CompactionRequest, EngineEvent, PromptRequest, SessionEngine, SideQuestionOutcome,
    SideQuestionRequest,
};
use pa_core::session_engine::agent_messaging::{
    AgentFamilyRelationship, AgentMessageSendInput, SPAWN_KICKOFF_ID_PREFIX,
};
use pa_core::session_engine::decision_api::{
    RefusedDecisionReply, ResolvedDecisionModel, ServedDecision,
};
use pa_core::session_engine::side_question::SideQuestionSink;
use tokio_util::sync::CancellationToken;

/// The decision child's engine.
pub struct DecisionEngine {
    /// The decision model resolved once at engine start, or the actionable
    /// refusal every decision answers with.
    model: Result<ResolvedDecisionModel, String>,
    /// The tagged-reply sender over the supervisor link.
    sender: Arc<LinkAgentMessageController>,
    /// The sender's identity source: the worker's session summary.
    own_summary: Arc<Mutex<Option<Value>>>,
    /// The engine's own runtime: the decision call and the reply send are
    /// async, `run_prompt` is not — a current-thread runtime serves every
    /// `block_on` (the engine spawns nothing).
    runtime: AsyncSafeRuntime,
    /// The running turn's cancellation: replaced at the start of every
    /// `run_prompt`, cancelled by `abort_in_flight_turn`.
    turn_cancel: Mutex<CancellationToken>,
}

impl DecisionEngine {
    /// Build the engine over the worker's supervisor link; the worker's
    /// session summary (pushed through `set_session_summary`) becomes the
    /// sender identity.
    ///
    /// # Panics
    ///
    /// Panics when the engine runtime cannot start.
    #[must_use]
    pub fn new(
        cwd: &Path,
        agent_dir: &Path,
        link: Arc<crate::supervisor_link::SupervisorLink>,
        active_session_id: String,
        worker_token: String,
    ) -> Self {
        let own_summary: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let sender = Arc::new(LinkAgentMessageController::new(
            link,
            active_session_id,
            worker_token,
            Arc::clone(&own_summary),
            None,
        ));
        // The decision model selection resolves once here, at engine
        // start; every decision re-resolves its request credential
        // (the expiry check, the OAuth refresh) through the resolved
        // model's per-request seam. A failed resolution keeps its
        // actionable refusal for every decision.
        let model = pa_core::session_engine::decision_api::resolve_decision_model(cwd, agent_dir);
        Self {
            model,
            own_summary,
            sender,
            runtime: AsyncSafeRuntime::new_current_thread().expect("decision engine runtime"),
            turn_cancel: Mutex::new(CancellationToken::new()),
        }
    }

    /// The raw delivered body: the agent-message row carries it in
    /// `details.message`; a plain prompt is its own body.
    fn raw_message(request: &PromptRequest) -> &str {
        request
            .custom_message
            .as_ref()
            .and_then(|row| row.get("details"))
            .and_then(|details| details.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(&request.message)
    }

    /// Send one tagged reply to the parent through the supervisor link:
    /// the target is the parent id the worker already knows — the durable
    /// parent edge in its pushed session summary — so a reply never
    /// fetches the family roster just to find it. The reply rides the
    /// follow-up lane: its arrival queues behind the parent's running turn
    /// instead of steering (interrupting) it.
    /// Delivery is cancellation-aware: a cancel that lands after the
    /// turn's last check still stops the send before either delivery leg,
    /// including the supervisor fallback after a refused direct ticket.
    fn send_reply(&self, message: &Value, aborted: &dyn Fn() -> bool) -> anyhow::Result<()> {
        let summary = self
            .own_summary
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // Only the parent edge names the target; the identity's own id is
        // unused here. The target prefers the parent's live active id and
        // falls back to its durable session id: a woken (passivated)
        // child's summary carries no live id, and the durable id resolves
        // the same parent — a live worker directly, a passivated one
        // through its wake.
        let identity = FamilyIdentity::from_summary(summary.as_ref(), "");
        let target = identity
            .parent_active_session_id
            .or(identity.parent_session_id)
            .ok_or_else(|| {
                anyhow!("the decision child has no parent edge in its session summary")
            })?;
        let sender = Arc::clone(&self.sender);
        let message = message.to_string();
        self.runtime.block_on(async move {
            sender
                .send_agent_message_cancellable(
                    AgentMessageSendInput {
                        target,
                        message,
                        receiver_role: Some(AgentFamilyRelationship::Parent),
                        delivery_mode: Some("follow_up"),
                    },
                    aborted,
                )
                .await
                .map(|_| ())
        })
    }

    /// Serve one decision request message: run the shared decision path
    /// (one provider completion) with the engine-resolved model. The
    /// request's `state` carries the parent's guidance verbatim — the
    /// engine keeps no channel of its own. The call races the turn's
    /// cancellation, so an abort lands mid-call instead of after the
    /// whole decision bound.
    fn serve(
        &self,
        request: Value,
        cancel: &CancellationToken,
    ) -> anyhow::Result<(&ResolvedDecisionModel, ServedDecision)> {
        let resolved = match self.model.as_ref() {
            Ok(resolved) => resolved,
            Err(refusal) => return Err(anyhow!(refusal.clone())),
        };
        let served = self.runtime.block_on(async {
            tokio::select! {
                result = pa_core::session_engine::decision_api::serve_decision_request(
                    request,
                    resolved,
                ) => result,
                () = cancel.cancelled() => Err(anyhow!("the decision call was aborted")),
            }
        })?;
        Ok((resolved, served))
    }

    /// The event pair for an answer: the streaming update and the final
    /// message. Both carry a typed assistant message — one text block, the
    /// resolved model's `api`, a real usage, `StopReason::Stop` — because
    /// `turn.rs` persists the final message verbatim and every later reader
    /// deserializes it: the reopened or revived child's context builder and
    /// the exit capture's `last_assistant_text_from_file` skip a row that
    /// does not parse. The update is a wire frame only and never persists,
    /// so the final message is the one row the cost ledger bills; a row
    /// without usage reads as a free call.
    fn answer_rows(
        api: &str,
        provider: &str,
        model: &str,
        text: &str,
        usage: pa_types::ai::Usage,
    ) -> (EngineEvent, EngineEvent) {
        let now = crate::util::now_ms();
        let row = |text: &str| {
            let message = pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: text.to_string(),
                        text_signature: None,
                        rest: serde_json::Map::default(),
                    },
                )],
                api: api.to_string(),
                provider: provider.to_string(),
                model: model.to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage,
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: now,
                rest: serde_json::Map::default(),
            };
            // The role-tagged session shape: the row persists and reads
            // back as an assistant message (the store's `AgentMessage`
            // tag), so the answer stays reachable for every later reader.
            serde_json::to_value(pa_types::session::AgentMessage::Assistant(message))
                .expect("the typed assistant row serializes")
        };
        (
            EngineEvent::AssistantUpdate {
                message: AssistantSnapshot::Wire(row("")),
                stream_event: None,
            },
            EngineEvent::AssistantMessage(row(text)),
        )
    }
}

impl SessionEngine for DecisionEngine {
    /// The worker's live session summary: the sender identity block of the
    /// tagged replies.
    fn set_session_summary(&self, summary: Value) {
        *self
            .own_summary
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(summary);
    }

    /// The whole-worker gate passes: the engine holds no kernel, no cron,
    /// no RLM children of its own, and no memory-only input — the
    /// worker-side idle fences (attachment, queued lanes, live bash) are
    /// the whole gate, so an idle decision child passivates instead of
    /// staying resident.
    fn can_passivate_worker(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(std::future::ready(true))
    }

    /// Every abort path sets the worker's cancel flag before this hook, so
    /// an abort that lands before `run_prompt` replaces the token is still
    /// caught by the run's `aborted()` checks.
    fn abort_in_flight_turn(&self) {
        self.turn_cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancel();
    }

    fn run_side_question(
        &self,
        _request: SideQuestionRequest,
        _signal: &pa_agent::abort::AbortSignal,
        _sink: &SideQuestionSink,
    ) -> SideQuestionOutcome {
        SideQuestionOutcome::Failed {
            answer: String::new(),
            error: "a decision child answers decision requests only".to_string(),
        }
    }

    fn run_compaction(
        &self,
        _request: CompactionRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        CompactionOutcome::Failed {
            error: "a decision child has no conversation to compact".to_string(),
        }
    }

    fn run_branch_summary(
        &self,
        _request: BranchSummaryRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> BranchSummaryOutcome {
        BranchSummaryOutcome::Failed {
            error: "a decision child has no branches to summarize".to_string(),
        }
    }

    fn rebuild_session_context(
        &self,
        _branch_entries: Vec<pa_types::session::FileEntry>,
        _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn run_prompt(
        &self,
        _prompt_index: usize,
        request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let cancelled = || EngineEvent::Done(Err("prompt cancelled".to_string()));
        let cancel = CancellationToken::new();
        *self
            .turn_cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cancel.clone();
        // The accepted row: the injected agent-message row, or the plain prompt.
        let accepted_row = match &request.custom_message {
            Some(custom) => custom.clone(),
            None => json!({
                "role": "user",
                "content": request.message.clone(),
                "timestamp": crate::util::now_ms(),
            }),
        };
        let accepted = match &request.custom_message {
            Some(_) => EngineEvent::CustomMessage(accepted_row.clone()),
            None => EngineEvent::UserMessage(accepted_row.clone()),
        };
        if !emit(accepted) {
            emit(cancelled());
            return;
        }
        if aborted() {
            emit(cancelled());
            return;
        }
        // The spawn kickoff (the task row `rlm.spawn` delivers) readies the
        // child; every other message is a decision request, and one that
        // does not parse answers with an error reply.
        let kickoff = request
            .custom_message
            .as_ref()
            .and_then(|row| row.pointer("/details/id"))
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with(SPAWN_KICKOFF_ID_PREFIX));
        if kickoff {
            // The ready row is typed like the answer rows (the exit capture
            // and the revived context read it the same way) but reports no
            // model call: the readiness label, a zero usage, and no api.
            let (update, message) = Self::answer_rows(
                "",
                "decision",
                "system-1",
                "Decision child ready.",
                pa_types::ai::Usage::default(),
            );
            for event in [update, message] {
                if !emit(event) {
                    emit(cancelled());
                    return;
                }
            }
            // The ready answer is also the child's first tagged reply: the
            // parent's registry records it (`replied_since_task`), so the
            // spawn's settle watcher withholds the no-reply exit notice —
            // one less parent run — and the caller learns the child serves.
            // The reply is best-effort: a child whose parent edge is not
            // known yet still readies (the notice is the fallback).
            let reply = self.send_reply(
                &json!({
                    "type": "decision_api.decision",
                    "seq": Value::Null,
                    "note": "Decision child ready.",
                }),
                aborted,
            );
            if aborted() {
                emit(cancelled());
                return;
            }
            let _ = reply;
            emit(EngineEvent::Done(Ok(())));
            return;
        }
        // The reply echoes whatever `seq` the request carried — including
        // none: a request without a `seq` still answers (a silent Done(Err)
        // here would leave the parent waiting on a turn that already
        // ended).
        let (seq, result) = match serde_json::from_str::<Value>(Self::raw_message(&request)) {
            Ok(mut body) => {
                let seq = body
                    .as_object_mut()
                    .and_then(|body| body.remove("seq"))
                    .unwrap_or(Value::Null);
                (seq, self.serve(body, &cancel))
            }
            Err(error) => (
                Value::Null,
                Err(anyhow!(
                    "a decision request must be a JSON object; the message is not JSON ({error})"
                )),
            ),
        };
        // Cancellation can arrive while the bounded decision call runs:
        // either reply - the decision or its failure - must not reach the
        // parent once the turn is cancelled.
        if aborted() {
            emit(cancelled());
            return;
        }
        match result {
            Ok((resolved, served)) => {
                // The answer rows persist first: the completed decision and
                // its usage reach the transcript and the cost ledger even
                // when the reply delivery below fails, and the rows exist
                // before the run's closing frames either way.
                let text = json!({ "action": served.action }).to_string();
                let (provider, model) = resolved.provider_and_id();
                let (update, final_message) =
                    Self::answer_rows(resolved.api(), provider, model, &text, served.usage);
                for event in [update, final_message.clone()] {
                    if !emit(event) {
                        emit(cancelled());
                        return;
                    }
                }
                let EngineEvent::AssistantMessage(turn_message) = final_message else {
                    unreachable!("answer_rows returns an AssistantMessage");
                };
                let reply = json!({
                    "type": "decision_api.decision",
                    "seq": seq,
                    "model": resolved.label(),
                    "decision": served.action,
                });
                if let Err(error) = self.send_reply(&reply, aborted) {
                    if aborted() {
                        emit(cancelled());
                        return;
                    }
                    emit(EngineEvent::Done(Err(format!(
                        "the decision reply could not reach the parent: {error:#}"
                    ))));
                    return;
                }
                if !emit(EngineEvent::TurnEnd {
                    message: turn_message.clone(),
                    tool_results: Vec::new(),
                }) {
                    emit(cancelled());
                    return;
                }
                // Main's aborted marker: the decision engine's own runs
                // complete normally (a cancel emits the cancelled error
                // before this frame, never an aborted agent_end).
                if !emit(EngineEvent::AgentEnd {
                    messages: vec![accepted_row, turn_message],
                    aborted: false,
                }) {
                    emit(cancelled());
                    return;
                }
                emit(EngineEvent::Done(Ok(())));
            }
            Err(error) => {
                // A refused reply is a completed call: its row persists with
                // the call's usage, so the transcript keeps the model's reply
                // and the cost ledger bills the call.
                if let (Some(refused), Ok(resolved)) = (
                    error.downcast_ref::<RefusedDecisionReply>(),
                    self.model.as_ref(),
                ) {
                    let (provider, model) = resolved.provider_and_id();
                    let (update, message) = Self::answer_rows(
                        resolved.api(),
                        provider,
                        model,
                        &refused.reply,
                        refused.usage,
                    );
                    for event in [update, message] {
                        if !emit(event) {
                            emit(cancelled());
                            return;
                        }
                    }
                }
                // The failure reaches the parent as a tagged error reply, so
                // its await fails fast instead of timing out.
                let reply = json!({
                    "type": "decision_api.decision",
                    "seq": seq,
                    "error": format!("{error:#}"),
                });
                let delivery = self.send_reply(&reply, aborted);
                if aborted() {
                    emit(cancelled());
                    return;
                }
                let failure = match delivery {
                    Ok(()) => format!("the decision failed: {error:#}"),
                    Err(delivery) => format!(
                        "the decision failed: {error:#}; its error reply could not reach the \
                         parent: {delivery:#}"
                    ),
                };
                emit(EngineEvent::Done(Err(failure)));
            }
        }
    }
}

#[cfg(test)]
mod tests;
