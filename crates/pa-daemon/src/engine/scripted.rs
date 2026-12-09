use super::{
    json, AbortSignal, AssistantSnapshot, BranchSummaryOutcome, BranchSummaryRequest,
    BranchSummaryRun, CompactionOutcome, CompactionRequest, CompactionRun, EngineEvent,
    PromptRequest, ProviderRetryPolicy, Result, SessionEngine, SideQuestionOutcome,
    SideQuestionRequest, SideQuestionSink, Value, UNBOUNDED_BACKOFF_MS,
};

#[derive(Debug, Default)]
pub struct ScriptedEngine {
    responses: Vec<Value>,
    side_question: SideQuestionScript,
    compaction: CompactionScript,
    branch_summary: CompactionScript,
    goal: Option<ScriptedGoal>,
    model: Option<Value>,
}

#[derive(Debug)]
struct ScriptedGoal {
    state: Value,
    message: String,
    emit_update_on_prompt: bool,
}

#[derive(Debug, Default)]
struct CompactionScript {
    responses: Vec<Value>,
    next: std::sync::atomic::AtomicUsize,
}

#[derive(Debug, Clone, Default)]
struct SideQuestionScript {
    responses: Vec<Value>,
    retry: Option<ProviderRetryPolicy>,
}

impl ScriptedEngine {
    /// # Errors
    pub fn from_value(script: &Value) -> Result<Self> {
        let responses = script
            .get("responses")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let side_question = script
            .get("sideQuestion")
            .map(|side_question| SideQuestionScript {
                responses: side_question
                    .get("responses")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                retry: side_question.get("retry").map(|retry| ProviderRetryPolicy {
                    enabled: retry
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    max_retries: retry.get("maxRetries").and_then(Value::as_u64).unwrap_or(0)
                        as u32,
                    base_delay_ms: retry
                        .get("baseDelayMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    max_retry_delay_ms: retry
                        .get("maxRetryDelayMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    max_delay_ms: UNBOUNDED_BACKOFF_MS,
                }),
            })
            .unwrap_or_default();
        let compaction = script
            .get("compaction")
            .map(|compaction| CompactionScript {
                responses: compaction
                    .get("responses")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                next: std::sync::atomic::AtomicUsize::new(0),
            })
            .unwrap_or_default();
        let branch_summary = script
            .get("branchSummary")
            .map(|branch_summary| CompactionScript {
                responses: branch_summary
                    .get("responses")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                next: std::sync::atomic::AtomicUsize::new(0),
            })
            .unwrap_or_default();
        let goal = script
            .get("goal")
            .filter(|goal| !goal.is_null())
            .map(|goal| ScriptedGoal {
                state: goal.get("state").cloned().unwrap_or_else(|| {
                    json!({
                        "active": goal.get("status").and_then(Value::as_str) == Some("active"),
                        "status": goal.get("status").cloned().unwrap_or(json!("idle")),
                        "objective": goal.get("objective").cloned().unwrap_or(Value::Null),
                        "continuationsUsed": 0,
                    })
                }),
                message: goal.get("message").and_then(Value::as_str).map_or_else(
                    || {
                        format!(
                            "[goal: continuation]\n\n{}",
                            goal.get("objective").and_then(Value::as_str).unwrap_or("")
                        )
                    },
                    str::to_string,
                ),
                emit_update_on_prompt: goal
                    .get("emitUpdateOnPrompt")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        let model = script
            .get("model")
            .filter(|model| !model.is_null())
            .cloned();
        Ok(ScriptedEngine {
            responses,
            side_question,
            compaction,
            branch_summary,
            goal,
            model,
        })
    }

    /// # Errors
    pub fn from_file(path: &std::path::Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        Self::from_value(&serde_json::from_str(&content)?)
    }

    fn response_text(response: &Value) -> String {
        match response {
            Value::String(text) => text.clone(),
            Value::Object(_) => response
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            _ => String::new(),
        }
    }

    fn response_delay_ms(response: &Value) -> u64 {
        response
            .get("delayMs")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(60_000)
    }
}

fn scripted_usage() -> Value {
    json!({
        "input": 120, "output": 8, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": 128,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 },
    })
}

impl SessionEngine for ScriptedEngine {
    fn model_metadata(&self) -> Option<Value> {
        self.model.clone()
    }

    fn goal_state_value(&self) -> Value {
        self.goal.as_ref().map_or_else(
            || serde_json::to_value(pa_core::goals::empty_goal_state()).unwrap_or(Value::Null),
            |goal| goal.state.clone(),
        )
    }

    fn mint_post_compaction_goal_continuation(&self) -> Option<crate::engine::GoalContinuation> {
        let goal = self.goal.as_ref()?;
        Some(crate::engine::GoalContinuation {
            request: crate::engine::PromptRequest {
                batch: Vec::new(),
                message: goal.message.clone(),
                images: Vec::new(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: Some(json!({
                    "role": "custom",
                    "customType": "goal_context",
                    "content": goal.message,
                    "display": true,
                    "details": {
                        "kind": "continuation",
                        "objective": goal.state.get("objective").cloned().unwrap_or(Value::Null),
                    },
                    "timestamp": crate::util::now_ms(),
                })),
            },
            goal_update: Some(goal.state.clone()),
            pending_handle: None,
        })
    }

    fn run_prompt(
        &self,
        prompt_index: usize,
        request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let cancelled = || EngineEvent::Done(Err("prompt cancelled".to_string()));
        let scripted = self.responses.get(prompt_index).cloned();
        let text = match &scripted {
            Some(response) => {
                let delay = std::time::Duration::from_millis(Self::response_delay_ms(response));
                if !abortable_sleep(delay, aborted) {
                    emit(cancelled());
                    return;
                }
                Self::response_text(response)
            }
            None => format!("echo: {}", request.message),
        };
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
        let mut batch_rows = Vec::new();
        for row in &request.batch {
            let mut content = vec![json!({ "type": "text", "text": row.text })];
            for image in &row.images {
                let mut block = match serde_json::to_value(image) {
                    Ok(Value::Object(block)) => Value::Object(block),
                    _ => continue,
                };
                if let Some(object) = block.as_object_mut() {
                    object.insert("type".to_string(), json!("image"));
                }
                content.push(block);
            }
            let accepted_row = json!({
                "role": "user",
                "content": content,
                "timestamp": crate::util::now_ms(),
            });
            batch_rows.push(accepted_row.clone());
            if !emit(EngineEvent::UserMessage(accepted_row)) {
                emit(cancelled());
                return;
            }
        }
        if let Some(goal) = self.goal.as_ref().filter(|goal| goal.emit_update_on_prompt) {
            if !emit(EngineEvent::GoalUpdate {
                goal: goal.state.clone(),
            }) {
                emit(cancelled());
                return;
            }
        }
        let usage = scripted_usage();
        if !emit(EngineEvent::AssistantUpdate {
            message: AssistantSnapshot::Wire(
                json!({"role": "assistant", "content": "", "provider": "scripted", "model": "faux-1", "usage": usage, "timestamp": crate::util::now_ms()}),
            ),
            stream_event: None,
        }) {
            emit(cancelled());
            return;
        }
        let scripted_tools = scripted
            .as_ref()
            .and_then(|response| response.get("toolCalls"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let final_message = if scripted_tools.is_empty() {
            json!({"role": "assistant", "content": text, "provider": "scripted", "model": "faux-1", "usage": usage, "timestamp": crate::util::now_ms()})
        } else {
            let mut content = vec![json!({ "type": "text", "text": text })];
            for call in &scripted_tools {
                if call.get("toolCallId").and_then(Value::as_str).is_some() {
                    content.push(json!({
                        "type": "toolCall",
                        "id": call.get("toolCallId").cloned().unwrap_or(Value::Null),
                        "name": call.get("toolName").cloned().unwrap_or(json!("scripted_tool")),
                        "arguments": call.get("args").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
            json!({"role": "assistant", "content": content, "provider": "scripted", "model": "faux-1", "usage": usage, "timestamp": crate::util::now_ms()})
        };
        if !emit(EngineEvent::AssistantMessage(final_message.clone())) {
            emit(cancelled());
            return;
        }
        let mut tool_results = Vec::with_capacity(scripted_tools.len());
        for call in scripted_tools {
            let Some(tool_call_id) = call.get("toolCallId").and_then(Value::as_str) else {
                continue;
            };
            let tool_call_id = tool_call_id.to_string();
            let tool_name = call
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("scripted_tool")
                .to_string();
            let is_error = call
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result_text = call.get("result").cloned().unwrap_or(Value::Null);
            if !emit(EngineEvent::ToolExecutionStart {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                args: call.get("args").cloned().unwrap_or(Value::Null),
            }) {
                emit(cancelled());
                return;
            }
            if let Some(delay) = call.get("delayMs").and_then(Value::as_u64) {
                if delay > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
            }
            if !emit(EngineEvent::ToolExecutionEnd {
                tool_call_id: tool_call_id.clone(),
                result: json!({
                    "content": [{ "type": "text", "text": result_text.clone() }],
                    "details": Value::Null,
                    "isError": is_error,
                }),
                is_error,
            }) {
                emit(cancelled());
                return;
            }
            let result_message = json!({
                "role": "toolResult",
                "toolCallId": tool_call_id,
                "toolName": tool_name,
                "content": [{ "type": "text", "text": result_text }],
                "isError": is_error,
                "timestamp": crate::util::now_ms(),
            });
            if !emit(EngineEvent::ToolResultMessage(result_message.clone())) {
                emit(cancelled());
                return;
            }
            tool_results.push(result_message);
        }
        if !emit(EngineEvent::TurnEnd {
            message: final_message.clone(),
            tool_results: tool_results.clone(),
        }) {
            emit(cancelled());
            return;
        }
        let mut run_messages = vec![accepted_row];
        run_messages.extend(batch_rows);
        run_messages.push(final_message);
        run_messages.extend(tool_results);
        if !emit(EngineEvent::AgentEnd {
            aborted: false,
            messages: run_messages,
        }) {
            emit(cancelled());
            return;
        }
        emit(EngineEvent::Done(Ok(())));
    }

    fn run_side_question(
        &self,
        request: SideQuestionRequest,
        signal: &AbortSignal,
        sink: &SideQuestionSink,
    ) -> SideQuestionOutcome {
        use pa_core::session_engine::provider_retry::{
            complete_with_provider_retry, DEFAULT_PROVIDER_RETRY_POLICY,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        if self.side_question.responses.is_empty() {
            let answer = format!("echo: {}", request.question);
            if signal.is_aborted() || !sink(&answer) {
                return SideQuestionOutcome::Aborted { answer };
            }
            return SideQuestionOutcome::Complete { answer };
        }

        let policy = self
            .side_question
            .retry
            .clone()
            .unwrap_or(DEFAULT_PROVIDER_RETRY_POLICY);
        let responses = StdArc::new(self.side_question.responses.clone());
        let attempt_index = StdArc::new(AtomicUsize::new(0));
        let sink = StdArc::clone(sink);
        let signal = signal.clone();
        let wait_signal = signal.clone();
        let attempt_signal = signal.clone();
        let result = futures::executor::block_on(complete_with_provider_retry(
            &policy,
            Some(&signal),
            move |delay| {
                let wait_signal = wait_signal.clone();
                async move { abortable_sleep(delay, &|| wait_signal.is_aborted()) }
            },
            move || {
                let responses = StdArc::clone(&responses);
                let attempt_index = StdArc::clone(&attempt_index);
                let sink = StdArc::clone(&sink);
                let signal = attempt_signal.clone();
                async move {
                    let index = attempt_index.fetch_add(1, Ordering::SeqCst);
                    let Some(entry) = responses.get(index) else {
                        anyhow::bail!("No more scripted side-question responses");
                    };
                    Ok(scripted_side_question_turn(entry, &sink, &signal))
                }
            },
        ));
        let failed = |answer: String, error: String| SideQuestionOutcome::Failed { answer, error };
        match result {
            Ok(message) => {
                let text = match &message.content[0] {
                    pa_agent::types::AssistantContent::Text(text) => text.text.clone(),
                    _ => String::new(),
                };
                match message.stop_reason {
                    pa_agent::types::StopReason::Stop => {
                        SideQuestionOutcome::Complete { answer: text }
                    }
                    pa_agent::types::StopReason::Aborted => {
                        SideQuestionOutcome::Aborted { answer: text }
                    }
                    _ => failed(
                        text,
                        message
                            .error_message
                            .unwrap_or_else(|| "Side question failed".to_string()),
                    ),
                }
            }
            Err(error) => failed(String::new(), error.to_string()),
        }
    }
    fn run_compaction(
        &self,
        _request: CompactionRequest,
        signal: &AbortSignal,
    ) -> CompactionOutcome {
        let Some(entry) = (|| {
            let index = self
                .compaction
                .next
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |current| {
                        Some(if current + 1 >= self.compaction.responses.len() {
                            0
                        } else {
                            current + 1
                        })
                    },
                )
                .ok()?;
            self.compaction.responses.get(index)
        })() else {
            return CompactionOutcome::Compacted {
                run: Box::new(CompactionRun {
                    result: json!({
                        "summary": "scripted compaction summary",
                        "firstKeptEntryId": "",
                        "tokensBefore": 0,
                        "details": { "readFiles": [], "modifiedFiles": [] },
                    }),
                    usage: None,
                    entry: Value::Null,
                    ipython_state: None,
                }),
            };
        };
        if let Some(error) = entry.get("error").and_then(Value::as_str) {
            return if entry.get("skipped").and_then(Value::as_bool) == Some(true) {
                CompactionOutcome::Skipped {
                    message: error.to_string(),
                }
            } else {
                CompactionOutcome::Failed {
                    error: error.to_string(),
                }
            };
        }
        let delay_ms = Self::response_delay_ms(entry);
        if delay_ms > 0
            && !abortable_sleep(std::time::Duration::from_millis(delay_ms), &|| {
                signal.is_aborted()
            })
        {
            return CompactionOutcome::Aborted;
        }
        if signal.is_aborted() {
            return CompactionOutcome::Aborted;
        }
        let result = json!({
            "summary": entry.get("summary").and_then(Value::as_str).unwrap_or_default(),
            "firstKeptEntryId": entry.get("firstKeptEntryId").and_then(Value::as_str).unwrap_or_default(),
            "tokensBefore": entry.get("tokensBefore").and_then(Value::as_u64).unwrap_or_default(),
            "details": entry.get("details").cloned().unwrap_or_else(|| json!({
                "readFiles": [], "modifiedFiles": [],
            })),
        });
        CompactionOutcome::Compacted {
            run: Box::new(CompactionRun {
                result,
                usage: entry.get("usage").cloned().filter(|usage| !usage.is_null()),
                entry: Value::Null,
                ipython_state: None,
            }),
        }
    }

    fn run_branch_summary(
        &self,
        _request: BranchSummaryRequest,
        signal: &AbortSignal,
    ) -> BranchSummaryOutcome {
        let Some(entry) = (|| {
            let index = self
                .branch_summary
                .next
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |current| {
                        Some(if current + 1 >= self.branch_summary.responses.len() {
                            0
                        } else {
                            current + 1
                        })
                    },
                )
                .ok()?;
            self.branch_summary.responses.get(index)
        })() else {
            return BranchSummaryOutcome::Complete {
                run: BranchSummaryRun {
                    summary: "scripted branch summary".to_string(),
                    usage: None,
                    details: Some(json!({ "readFiles": [], "modifiedFiles": [] })),
                    model: None,
                },
            };
        };
        if let Some(error) = entry.get("error").and_then(Value::as_str) {
            return BranchSummaryOutcome::Failed {
                error: error.to_string(),
            };
        }
        let delay_ms = Self::response_delay_ms(entry);
        if delay_ms > 0
            && !abortable_sleep(std::time::Duration::from_millis(delay_ms), &|| {
                signal.is_aborted()
            })
        {
            return BranchSummaryOutcome::Aborted;
        }
        if signal.is_aborted() {
            return BranchSummaryOutcome::Aborted;
        }
        BranchSummaryOutcome::Complete {
            run: BranchSummaryRun {
                summary: entry
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                usage: entry.get("usage").cloned().filter(|usage| !usage.is_null()),
                details: entry.get("details").cloned().filter(|d| !d.is_null()),
                model: (|| {
                    let provider = entry.get("provider")?.as_str()?.to_string();
                    let model_id = entry.get("modelId")?.as_str()?.to_string();
                    Some((provider, model_id))
                })(),
            },
        }
    }

    fn rebuild_session_context(
        &self,
        _branch_entries: Vec<pa_types::session::FileEntry>,
        _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> Result<()> {
        Ok(())
    }
}

fn scripted_side_question_turn(
    entry: &Value,
    sink: &SideQuestionSink,
    signal: &AbortSignal,
) -> pa_agent::types::AssistantMessage {
    use pa_agent::types::{
        AssistantContent, AssistantMessage, AssistantMessageDiagnostic, StopReason, TextContent,
    };
    let base = || AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: String::new(),
            text_signature: None,
        })],
        api: String::new(),
        provider: "scripted".to_string(),
        model: "faux-1".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pa_agent::types::Usage::zero(),
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
    };
    let mut message = base();
    let set_text = |message: &mut AssistantMessage, text: &str| {
        let AssistantContent::Text(block) = &mut message.content[0] else {
            return;
        };
        block.text = text.to_string();
    };
    let text = ScriptedEngine::response_text(entry);
    if let Some(error) = entry.get("error").and_then(Value::as_str) {
        let kind = entry.get("kind").and_then(Value::as_str);
        let status = entry.get("status").and_then(Value::as_u64);
        let retry_after_ms = entry.get("retryAfterMs").and_then(Value::as_u64);
        message.stop_reason = StopReason::Error;
        message.error_message = Some(error.to_string());
        message.diagnostics = Some(vec![AssistantMessageDiagnostic {
            kind: "provider_stream_failure".to_string(),
            timestamp: 0,
            error: None,
            details: Some(json!({
                "kind": kind,
                "status": status,
                "retryAfterMs": retry_after_ms,
            })),
        }]);
        return message;
    }
    if signal.is_aborted() || !sink(&text) {
        set_text(&mut message, &text);
        message.stop_reason = StopReason::Aborted;
        return message;
    }
    let delay_ms = ScriptedEngine::response_delay_ms(entry);
    if delay_ms > 0
        && !abortable_sleep(std::time::Duration::from_millis(delay_ms), &|| {
            signal.is_aborted()
        })
    {
        set_text(&mut message, &text);
        message.stop_reason = StopReason::Aborted;
        return message;
    }
    if signal.is_aborted() {
        set_text(&mut message, &text);
        message.stop_reason = StopReason::Aborted;
        return message;
    }
    set_text(&mut message, &text);
    message
}

fn abortable_sleep(delay: std::time::Duration, aborted: &dyn Fn() -> bool) -> bool {
    let mut remaining = delay;
    while !remaining.is_zero() {
        if aborted() {
            return false;
        }
        let slice = remaining.min(std::time::Duration::from_millis(25));
        std::thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
    !aborted()
}
