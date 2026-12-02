//! The A2A server over daemon sessions. Each `contextId` owns one daemon
//! session, and its tasks run one at a time. A task is one `PromptAndWait`
//! turn, then the idle wait with RLM quiescence, so the follow-up turns of
//! the task's child agents and background cells belong to the task.
//!
//! Only runs whose `agent_start` carries the task's admission id or the
//! `continuation` tag reach the task.
//!
//! Between tasks the server detaches from the session, so the daemon's idle
//! passivation can reclaim the worker; the next task re-opens the session
//! file (a live worker is reused) and attaches again.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pa_types::daemon::{DaemonCommand, DaemonResponse, PromptInput};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::broadcast;

use super::jsonrpc::{self, A2aError};
use super::tasks::{ContextKey, SubscribeError, Tasks};
use super::types::{
    extract_assistant_usage, parse_choice_selection, prompt_text, ChoiceSelectionError,
    ListTasksParams, Message, NegotiatedExtensions, PartsError, Role, SendMessageConfiguration,
    SendMessageRequest, StreamResponse, Task, TaskQuery, TaskState,
};
use crate::acp::daemon::{
    acquire_session_input_pause, attach_daemon_session, create_daemon_session,
    release_session_input_pause, stop_session_work, summary_str, DaemonLink, LinkFrame,
};
use crate::acp::types::AcpSessionUpdate;
use crate::acp::wire_events::{wire_updates, WireMappingState};

const CONTEXTS_FILE_NAME: &str = "a2a-contexts.json";
const CONTEXTS_FILE_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedContexts {
    version: u32,
    contexts: BTreeMap<String, BTreeMap<String, String>>,
}

pub struct A2aOptions {
    pub socket_path: PathBuf,
    /// Agent state directory (`<agent_dir>/a2a-contexts.json` lives here).
    pub agent_dir: PathBuf,
    pub bind_host: String,
    pub bind_port: u16,
    /// Client name -> bearer token. A client sees only the tasks and
    /// contexts it created.
    pub clients: BTreeMap<String, String>,
    /// Set when the one client's token was minted for this run: the agent
    /// dir its owner-only token file is written to once the listener binds.
    pub minted_token_dir: Option<PathBuf>,
    /// The most contexts with a live worker or task; a new context beyond
    /// it is refused.
    pub max_contexts: usize,
    /// The public URL of a TLS front: the card advertises it and a
    /// loopback bind accepts its `Host`.
    pub public_url: Option<String>,
    pub product_version: String,
    /// The session create for new contexts, built from the CLI flags.
    pub create: DaemonCommand,
}

pub(crate) enum Reply {
    Json(Value),
    /// An SSE stream: the request id, the task snapshot that opens it, and
    /// the live frames until the task's terminal status.
    Stream(Value, Box<Task>, broadcast::Receiver<StreamResponse>),
}

#[derive(Clone, Copy)]
struct SendDelivery {
    streaming: bool,
    extensions: NegotiatedExtensions,
}

#[derive(Debug, Clone)]
struct PendingChoice {
    choice_id: String,
    question: String,
    options: Vec<String>,
}

struct Running {
    task_id: String,
    admission_id: String,
    /// `CancelTask` owns the verdict: the flow leaves the settle to it.
    cancel_requested: bool,
    /// The failure of the task's latest run (a failed goal or autonomous
    /// continuation fails the task).
    run_error: Option<String>,
    /// The task's own prompt run has started: continuations before it
    /// belong to whatever ran ahead of the task.
    started: bool,
    /// Outstanding `rlm.ask_user_choice` requests in FIFO order; the front
    /// entry is the choice currently exposed as `TASK_STATE_INPUT_REQUIRED`.
    pending_choices: VecDeque<PendingChoice>,
    /// Shared ACP wire-event mapper for opt-in `trace-v1` events.
    wire_state: WireMappingState,
    /// Cumulative USD cost across assistant messages in this task.
    cumulative_cost_usd: f64,
    has_cost: bool,
}

struct Context {
    /// The daemon session hosting the conversation; empty until the first
    /// task creates it.
    active_session_id: String,
    /// The session file a later task re-opens (`None` for `--no-session`,
    /// whose client-owned worker never passivates).
    session_file: Option<String>,
    running: Option<Running>,
    /// Whether the session's current run counts toward the running task.
    crediting: bool,
    /// Held by the context's task flow for its whole turn.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// True for contexts restored from `a2a-contexts.json` until their first
    /// attach stops any orphaned work left by an abrupt prior server exit.
    restored_needs_reconcile: bool,
}

#[derive(Default)]
struct State {
    tasks: Tasks,
    contexts: HashMap<ContextKey, Context>,
    /// Daemon active session id -> context (the event routing).
    sessions: HashMap<String, ContextKey>,
    shutting_down: bool,
}

pub(crate) struct Server {
    link: Arc<DaemonLink>,
    state: Mutex<State>,
    create: DaemonCommand,
    max_contexts: usize,
    contexts_path: PathBuf,
    /// Set when an existing `a2a-contexts.json` could not be loaded: we
    /// warn and run in-memory without clobbering the file on disk.
    persist_blocked: bool,
    /// Serializes atomic snapshots to `contexts_path`.
    persist_lock: tokio::sync::Mutex<()>,
    /// Held while a new context is counted against the cap and admitted.
    new_contexts: tokio::sync::Mutex<()>,
}

impl Server {
    pub(crate) fn new(
        link: Arc<DaemonLink>,
        create: DaemonCommand,
        max_contexts: usize,
        contexts_path: PathBuf,
    ) -> Arc<Self> {
        let (contexts, persist_blocked) = load_initial_contexts(&create, &contexts_path);
        let state = State {
            contexts,
            ..State::default()
        };
        Arc::new(Self {
            link,
            state: Mutex::new(state),
            create: ensure_a2a_execution_mode(create),
            max_contexts,
            contexts_path,
            persist_blocked,
            persist_lock: tokio::sync::Mutex::new(()),
            new_contexts: tokio::sync::Mutex::new(()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Route the link's frames until the daemon connection closes.
    pub(crate) async fn pump_events(&self) {
        while let Some(frame) = self.link.next_frame().await {
            match frame {
                LinkFrame::Event(frame) => self.on_session_event(&frame),
                LinkFrame::SessionBinding(binding) => self.on_session_binding(&binding),
                LinkFrame::HeartbeatsChanged => {}
            }
        }
    }

    /// A worker re-host moved a context's session to a new active id: route
    /// its events under the new id and attach to it.
    fn on_session_binding(&self, binding: &Value) {
        let field = |key: &str| binding.get(key).and_then(Value::as_str).unwrap_or_default();
        let (previous, current) = (field("previousActiveSessionId"), field("activeSessionId"));
        let mut state = self.state();
        let Some(key) = state.sessions.remove(previous) else {
            return;
        };
        state.sessions.insert(current.to_string(), key.clone());
        if let Some(context) = state.contexts.get_mut(&key) {
            context.active_session_id = current.to_string();
        }
        let link = Arc::clone(&self.link);
        let current = current.to_string();
        tokio::spawn(async move {
            if let Err(error) = attach_daemon_session(&link, &current).await {
                eprintln!("a2a: re-attaching session {current}: {error:#}");
            }
        });
    }

    /// Only runs that count toward the running task reach it.
    fn on_session_event(&self, frame: &Value) {
        let mut state = self.state();
        apply_session_event(&mut state, frame);
    }

    /// Answer one request from the authenticated `client`.
    pub(crate) async fn dispatch(
        self: &Arc<Self>,
        request: jsonrpc::Request,
        client: &str,
        extensions: NegotiatedExtensions,
    ) -> Reply {
        let jsonrpc::Request { id, method, params } = request;
        match method.as_str() {
            "SendMessage" => {
                self.send_message(
                    id,
                    params,
                    client,
                    SendDelivery {
                        streaming: false,
                        extensions,
                    },
                )
                .await
            }
            "SendStreamingMessage" => {
                self.send_message(
                    id,
                    params,
                    client,
                    SendDelivery {
                        streaming: true,
                        extensions,
                    },
                )
                .await
            }
            "GetTask" => Reply::Json(match self.own_task(&id, params, client) {
                Ok(query) => match self.state().tasks.snapshot(
                    &query.id,
                    query.history_length,
                    extensions.trace_v1,
                ) {
                    Some(task) => task_reply(&id, &task),
                    None => task_not_found(&id, &query.id),
                },
                Err(reply) => reply,
            }),
            "ListTasks" => Reply::Json(match parse::<ListTasksParams>(&id, params) {
                Ok(params) => match self
                    .state()
                    .tasks
                    .list(client, &params, extensions.trace_v1)
                {
                    Ok(page) => jsonrpc::response(&id, &to_json(&page)),
                    Err(field) => jsonrpc::invalid_params(&id, field, "invalid value"),
                },
                Err(reply) => reply,
            }),
            "CancelTask" => Reply::Json(match self.own_task(&id, params, client) {
                Ok(query) => match self.cancel_task(&query.id, extensions.trace_v1).await {
                    Ok(task) => task_reply(&id, &task),
                    Err(error) => {
                        jsonrpc::a2a_error(&id, error, Some(json!({ "taskId": query.id })))
                    }
                },
                Err(reply) => reply,
            }),
            "SubscribeToTask" => match self.own_task(&id, params, client) {
                Ok(query) => match self.state().tasks.subscribe(
                    &query.id,
                    query.history_length,
                    extensions.trace_v1,
                ) {
                    Ok((task, frames)) => Reply::Stream(id, Box::new(task), frames),
                    Err(SubscribeError::NotFound) => Reply::Json(task_not_found(&id, &query.id)),
                    Err(SubscribeError::Terminal) => Reply::Json(jsonrpc::a2a_error(
                        &id,
                        A2aError::UnsupportedOperation,
                        Some(json!({ "taskId": query.id, "reason": "the task is terminal" })),
                    )),
                },
                Err(reply) => Reply::Json(reply),
            },
            "CreateTaskPushNotificationConfig"
            | "GetTaskPushNotificationConfig"
            | "ListTaskPushNotificationConfigs"
            | "DeleteTaskPushNotificationConfig" => Reply::Json(jsonrpc::a2a_error(
                &id,
                A2aError::PushNotificationNotSupported,
                None,
            )),
            "GetExtendedAgentCard" => Reply::Json(jsonrpc::a2a_error(
                &id,
                A2aError::UnsupportedOperation,
                None,
            )),
            _ => Reply::Json(jsonrpc::error_response(
                &id,
                jsonrpc::METHOD_NOT_FOUND,
                "Method not found",
                None,
            )),
        }
    }

    /// The caller's own task named by `params`. Another client's task
    /// answers exactly like an unknown one, checked before anything touches
    /// the task (spec 3.3.2, 13.1).
    fn own_task(&self, id: &Value, params: Value, client: &str) -> Result<TaskQuery, Value> {
        let query = parse::<TaskQuery>(id, params)?;
        if self.state().tasks.owned(client, &query.id) {
            Ok(query)
        } else {
            Err(task_not_found(id, &query.id))
        }
    }

    /// The task runs detached from the HTTP request, so a client disconnect
    /// never strands it.
    async fn send_message(
        self: &Arc<Self>,
        id: Value,
        params: Value,
        client: &str,
        delivery: SendDelivery,
    ) -> Reply {
        let request = match parse::<SendMessageRequest>(&id, params) {
            Ok(request) => request,
            Err(reply) => return Reply::Json(reply),
        };
        let mut message = request.message;
        let config = request.configuration.unwrap_or_default();
        if message.role != Role::User {
            return Reply::Json(jsonrpc::invalid_params(
                &id,
                "message.role",
                "a client message has the user role",
            ));
        }
        // Every reply part is the card's one output mode; a client that takes
        // none of it gets no task (the error table's "implied for an artifact").
        if !config.accepts_output(super::http::OUTPUT_MODE) {
            return Reply::Json(jsonrpc::a2a_error(
                &id,
                A2aError::ContentTypeNotSupported,
                Some(json!({ "supported": super::http::OUTPUT_MODE })),
            ));
        }
        if config.task_push_notification_config.is_some() {
            return Reply::Json(jsonrpc::a2a_error(
                &id,
                A2aError::PushNotificationNotSupported,
                None,
            ));
        }
        message.context_id = message.context_id.filter(|context| !context.is_empty());
        if let Some(referenced) = message.task_id.as_deref().filter(|task| !task.is_empty()) {
            return self
                .continue_task_message(id, client, referenced, &message, &config, delivery)
                .await;
        }
        let text = match prompt_text(&message.parts) {
            Ok(text) => text,
            Err(PartsError::Invalid(reason)) => {
                return Reply::Json(jsonrpc::invalid_params(&id, "message.parts", reason))
            }
            Err(PartsError::NotText) => {
                return Reply::Json(jsonrpc::a2a_error(
                    &id,
                    A2aError::ContentTypeNotSupported,
                    Some(json!({ "supported": super::http::INPUT_MODE })),
                ))
            }
        };
        let context = ContextKey {
            client: client.to_string(),
            id: message
                .context_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        };
        // New contexts are admitted one at a time, so the count and the
        // admission cannot interleave with another new context's.
        let new_context_gate = if self.state().contexts.contains_key(&context) {
            None
        } else {
            Some(self.new_contexts.lock().await)
        };
        if new_context_gate.is_some()
            && !self.state().contexts.contains_key(&context)
            && self.live_contexts().await >= self.max_contexts
        {
            return Reply::Json(server_error(
                &id,
                "CONTEXT_LIMIT_REACHED",
                &format!(
                    "The server already serves its limit of {} live contexts; retry later or send on an existing contextId",
                    self.max_contexts
                ),
            ));
        }
        let task_id = uuid::Uuid::new_v4().to_string();
        let (first, frames, mut status_watch) = {
            let mut state = self.state();
            if state.shutting_down {
                return Reply::Json(server_error(
                    &id,
                    "SHUTTING_DOWN",
                    "The server is shutting down",
                ));
            }
            message.task_id = Some(task_id.clone());
            message.context_id = Some(context.id.clone());
            state
                .contexts
                .entry(context.clone())
                .or_insert_with(|| Context {
                    active_session_id: String::new(),
                    session_file: None,
                    running: None,
                    crediting: false,
                    turn: Arc::default(),
                    restored_needs_reconcile: false,
                });
            state.tasks.admit(&task_id, client, message);
            let (first, frames) = state
                .tasks
                .subscribe(
                    &task_id,
                    config.history_length,
                    delivery.extensions.trace_v1,
                )
                .expect("an admitted task is live");
            let status_watch = state.tasks.status_watch(&task_id).expect("admitted");
            (first, frames, status_watch)
        };
        drop(new_context_gate);
        tokio::spawn(Arc::clone(self).run_task(task_id.clone(), context, text));
        if delivery.streaming {
            return Reply::Stream(id, Box::new(first), frames);
        }
        if !config.return_immediately {
            let _ = status_watch
                .wait_for(|(state, _)| state.is_terminal() || *state == TaskState::InputRequired)
                .await;
        }
        let snapshot = self.state().tasks.snapshot(
            &task_id,
            config.history_length,
            delivery.extensions.trace_v1,
        );
        Reply::Json(match snapshot {
            Some(task) => jsonrpc::response(&id, &json!({ "task": task })),
            None => task_not_found(&id, &task_id),
        })
    }

    /// A message naming a `taskId`. Its context is the task's; a different
    /// `contextId` is rejected. When the task is in `TASK_STATE_INPUT_REQUIRED`,
    /// the message answers the pending `rlm.ask_user_choice`; otherwise
    /// continuing a task is refused.
    async fn continue_task_message(
        &self,
        id: Value,
        client: &str,
        task_id: &str,
        message: &Message,
        config: &SendMessageConfiguration,
        delivery: SendDelivery,
    ) -> Reply {
        let context_id = message.context_id.as_deref();
        let parts = &message.parts;
        let prepared = {
            let state = self.state();
            let (Some(task_state), Some(task_context_key)) = (
                state.tasks.state(task_id),
                state.tasks.context(task_id).cloned(),
            ) else {
                return Reply::Json(task_not_found(&id, task_id));
            };
            // Another client's task answers like an unknown one.
            if !state.tasks.owned(client, task_id) {
                return Reply::Json(task_not_found(&id, task_id));
            }
            if context_id.is_some_and(|context_id| context_id != task_context_key.id) {
                return Reply::Json(jsonrpc::invalid_params(
                    &id,
                    "message.contextId",
                    "the contextId does not match the task's context",
                ));
            }
            if task_state != TaskState::InputRequired {
                let reason = if task_state.is_terminal() {
                    "the task is terminal; send a new message on its context"
                } else {
                    "the task is running and takes no more input; send a new message on its context"
                };
                return Reply::Json(jsonrpc::a2a_error(
                    &id,
                    A2aError::UnsupportedOperation,
                    Some(json!({
                        "taskId": task_id,
                        "contextId": task_context_key.id,
                        "reason": reason,
                    })),
                ));
            }
            let Some(context) = state.contexts.get(&task_context_key) else {
                return Reply::Json(task_not_found(&id, task_id));
            };
            let Some(pending) = context
                .running
                .as_ref()
                .filter(|running| running.task_id == task_id)
                .and_then(|running| running.pending_choices.front())
            else {
                return Reply::Json(jsonrpc::a2a_error(
                    &id,
                    A2aError::UnsupportedOperation,
                    Some(json!({
                        "taskId": task_id,
                        "contextId": task_context_key.id,
                        "reason": "the task has no pending input request",
                    })),
                ));
            };
            let index = match parse_choice_selection(parts, &pending.options, &pending.choice_id) {
                Ok(index) => index,
                Err(ChoiceSelectionError::Invalid(reason)) => {
                    return Reply::Json(jsonrpc::invalid_params(&id, "message.parts", &reason))
                }
                Err(ChoiceSelectionError::UnsupportedMedia) => {
                    return Reply::Json(jsonrpc::a2a_error(
                        &id,
                        A2aError::ContentTypeNotSupported,
                        Some(json!({ "supported": super::http::INPUT_MODE })),
                    ))
                }
            };
            let status_watch = state.tasks.status_watch(task_id).expect("live task");
            let before_seq = status_watch.borrow().1;
            let stream = if delivery.streaming {
                match state.tasks.subscribe(
                    task_id,
                    config.history_length,
                    delivery.extensions.trace_v1,
                ) {
                    Ok(pair) => Some(pair),
                    Err(SubscribeError::NotFound) => {
                        return Reply::Json(task_not_found(&id, task_id))
                    }
                    Err(SubscribeError::Terminal) => {
                        return Reply::Json(jsonrpc::a2a_error(
                            &id,
                            A2aError::UnsupportedOperation,
                            Some(json!({
                                "taskId": task_id,
                                "contextId": task_context_key.id,
                                "reason": "the task is terminal; send a new message on its context",
                            })),
                        ))
                    }
                }
            } else {
                None
            };
            (
                task_context_key.id,
                context.active_session_id.clone(),
                pending.choice_id.clone(),
                index,
                status_watch,
                before_seq,
                stream,
            )
        };
        let (
            task_context_id,
            active_session_id,
            choice_id,
            index,
            mut status_watch,
            before_seq,
            stream,
        ) = prepared;
        let response = self
            .link
            .request(DaemonCommand::AnswerUserChoice {
                id: None,
                active_session_id,
                choice_id,
                index: Some(index as u64),
                cancel: None,
                rest: Map::default(),
            })
            .await;
        match response {
            Ok(response) if response.success => {}
            Ok(response) => {
                return Reply::Json(jsonrpc::a2a_error(
                    &id,
                    A2aError::UnsupportedOperation,
                    Some(json!({
                        "taskId": task_id,
                        "contextId": task_context_id,
                        "reason": response
                            .error
                            .unwrap_or_else(|| "the user choice could not be answered".to_string()),
                    })),
                ));
            }
            Err(error) => {
                return Reply::Json(server_error(
                    &id,
                    "ANSWER_USER_CHOICE_FAILED",
                    &format!("{error:#}"),
                ));
            }
        }
        if let Some((first, frames)) = stream {
            return Reply::Stream(id, Box::new(first), frames);
        }
        if config.return_immediately {
            let _ = status_watch.wait_for(|(_, seq)| *seq > before_seq).await;
        } else {
            let _ = status_watch
                .wait_for(|(state, seq)| {
                    state.is_terminal() || (*state == TaskState::InputRequired && *seq > before_seq)
                })
                .await;
        }
        let snapshot = self.state().tasks.snapshot(
            task_id,
            config.history_length,
            delivery.extensions.trace_v1,
        );
        Reply::Json(match snapshot {
            Some(task) => jsonrpc::response(&id, &json!({ "task": task })),
            None => task_not_found(&id, task_id),
        })
    }

    /// The contexts that hold a worker or a live task.
    async fn live_contexts(&self) -> usize {
        let rows = self
            .link
            .request(DaemonCommand::List {
                id: None,
                all: None,
                cwd: None,
                session_dir: None,
                include_client_owned: Some(true),
                rest: Map::default(),
            })
            .await
            .ok()
            .and_then(|response| response.data)
            .and_then(|data| data.get("sessions").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let mut resident_sessions = HashSet::new();
        let mut resident_files = HashSet::new();
        for row in &rows {
            if let Some(id) = row.get("activeSessionId").and_then(Value::as_str) {
                resident_sessions.insert(id.to_string());
            }
            if let Some(file) = row.get("sessionFile").and_then(Value::as_str) {
                if !file.is_empty() {
                    resident_files.insert(file.to_string());
                }
            }
        }
        let state = self.state();
        let busy: HashSet<&ContextKey> = state
            .tasks
            .live_ids()
            .iter()
            .filter_map(|task_id| state.tasks.context(task_id))
            .collect();
        state
            .contexts
            .iter()
            .filter(|(key, context)| {
                busy.contains(key)
                    || resident_sessions.contains(&context.active_session_id)
                    || context
                        .session_file
                        .as_deref()
                        .is_some_and(|file| resident_files.contains(file))
            })
            .count()
    }

    /// Merge one updated `(client, contextId) -> session_file` mapping into
    /// `<agent_dir>/a2a-contexts.json` under a cross-process file lock so
    /// concurrent `--mode a2a` servers sharing an `agent_dir` do not clobber
    /// each other's persisted contexts.
    async fn persist_context(&self, key: &ContextKey, session_file: Option<String>) {
        if self.persist_blocked {
            return;
        }
        let _guard = self.persist_lock.lock().await;
        let path = self.contexts_path.clone();
        let key = key.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            merge_persisted_context(&path, &key, session_file.as_deref())
        })
        .await;
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!(
                    "a2a: warning: could not persist {}: {error:#}",
                    self.contexts_path.display()
                );
            }
            Err(error) => {
                eprintln!(
                    "a2a: warning: context persistence task failed for {}: {error}",
                    self.contexts_path.display()
                );
            }
        }
    }

    /// One task's flow: wait for the context's turn, run the prompt, and
    /// settle, unless `CancelTask` took the verdict.
    async fn run_task(self: Arc<Self>, task_id: String, key: ContextKey, text: String) {
        let turn = Arc::clone(&self.state().contexts[&key].turn);
        let _turn = turn.lock().await;
        let Some(mut status_watch) = self.state().tasks.status_watch(&task_id) else {
            return;
        };
        if status_watch.borrow().0.is_terminal() {
            return;
        }
        let outcome = self.run_turn(&task_id, &key, text, &mut status_watch).await;
        {
            let mut state = self.state();
            let state = &mut *state;
            let running = state.contexts[&key].running.as_ref();
            if !running.is_some_and(|running| running.cancel_requested) {
                match outcome.and_then(|()| {
                    running
                        .and_then(|running| running.run_error.clone())
                        .map_or(Ok(()), Err)
                }) {
                    Ok(()) => state.tasks.settle(&task_id, TaskState::Completed, None),
                    Err(error) => state.tasks.settle(&task_id, TaskState::Failed, Some(error)),
                };
            }
        }
        // A cancel that took the verdict settles once its stop finished;
        // the detach and the next task wait for that.
        let _ = status_watch
            .wait_for(|(state, _)| state.is_terminal())
            .await;
        let session = self.current_session(&key);
        if !session.is_empty() {
            let _ = self
                .link
                .request(DaemonCommand::Detach {
                    id: None,
                    active_session_id: Some(session),
                    rest: Map::default(),
                })
                .await;
        }
        let mut state = self.state();
        let context = state.contexts.get_mut(&key).expect("contexts stay");
        context.running = None;
        context.crediting = false;
    }

    /// The context's current daemon session id (a worker re-host moves it).
    fn current_session(&self, context: &ContextKey) -> String {
        self.state().contexts[context].active_session_id.clone()
    }

    /// Host the session, send the prompt, and wait for the run to settle.
    /// `Ok` once the turn and its child-agent work finished (or a cancel
    /// settled the task); `Err` is the FAILED status text.
    async fn run_turn(
        &self,
        task_id: &str,
        key: &ContextKey,
        text: String,
        status_watch: &mut tokio::sync::watch::Receiver<(TaskState, u64)>,
    ) -> Result<(), String> {
        let session = self.host_session(key).await?;
        let admission_id = format!("a2a-admission:{}", uuid::Uuid::new_v4());
        let prompt = {
            let mut state = self.state();
            if !state.tasks.start(task_id) {
                return Ok(());
            }
            let context = state.contexts.get_mut(key).expect("contexts stay");
            context.running = Some(Running {
                task_id: task_id.to_string(),
                admission_id: admission_id.clone(),
                cancel_requested: false,
                run_error: None,
                started: false,
                pending_choices: VecDeque::new(),
                wire_state: WireMappingState::default(),
                cumulative_cost_usd: 0.0,
                has_cost: false,
            });
            // Queued under the lock: a cancel that sees the task running
            // sends its stop after this prompt.
            self.link
                .dispatch(prompt_command(&session, text, admission_id))
                .map_err(|error| error.to_string())?
                .1
        };
        let response = tokio::select! {
            response = prompt => response,
            _ = status_watch.wait_for(|(state, _)| state.is_terminal()) => return Ok(()),
        };
        settled_ok(response)?;
        // The child-settle barrier: idle, every child agent settled, and
        // every background-cell notice delivered.
        let quiescent = self
            .link
            .dispatch(DaemonCommand::WaitForIdle {
                id: None,
                active_session_id: self.current_session(key),
                wait_for_rlm_quiescence: Some(true),
                timeout_ms: None,
                rest: Map::default(),
            })
            .map_err(|error| error.to_string())?
            .1;
        tokio::select! {
            response = quiescent => settled_ok(response),
            _ = status_watch.wait_for(|(state, _)| state.is_terminal()) => Ok(()),
        }
    }

    /// Make the context's session live and attached: the first task creates
    /// it; later tasks re-open its file (the daemon reuses a live worker and
    /// revives a passivated one) and attach.
    async fn host_session(&self, key: &ContextKey) -> Result<String, String> {
        let (mut active, raw_file, needs_reconcile) = {
            let state = self.state();
            let context = &state.contexts[key];
            (
                context.active_session_id.clone(),
                context.session_file.clone(),
                context.restored_needs_reconcile,
            )
        };
        // If a persisted session file disappeared after startup (or this
        // server runs with `--no-session`), start fresh rather than sending an
        // invalid `session_path` to the daemon.
        let file = (!is_no_session_create(&self.create))
            .then_some(raw_file)
            .flatten()
            .filter(|path| !active.is_empty() || std::path::Path::new(path).is_file());
        let mut persist_update: Option<Option<String>> = None;
        let mut attached_clients_before_attach: Option<u64> = None;
        if active.is_empty() || file.is_some() {
            let mut create = self.create.clone();
            if let DaemonCommand::Create { session_path, .. } = &mut create {
                session_path.clone_from(&file);
            }
            let summary = create_daemon_session(&self.link, create)
                .await
                .map_err(|error| format!("{error:#}"))?;
            attached_clients_before_attach = summary.get("attachedClients").and_then(Value::as_u64);
            let created = summary_str(&summary, "activeSessionId");
            let session_file = summary_str(&summary, "sessionFile");
            let next_file = (!session_file.is_empty()).then_some(session_file);
            {
                let mut state = self.state();
                state.sessions.remove(&active);
                state.sessions.insert(created.clone(), key.clone());
                let context = state.contexts.get_mut(key).expect("contexts stay");
                context.active_session_id.clone_from(&created);
                if context.session_file != next_file {
                    context.session_file.clone_from(&next_file);
                    persist_update = Some(next_file);
                }
            }
            active = created;
        }
        if let Some(session_file) = persist_update {
            self.persist_context(key, session_file).await;
        }
        attach_daemon_session(&self.link, &active)
            .await
            .map_err(|error| format!("{error:#}"))?;
        if needs_reconcile {
            if file.is_some() && attached_clients_before_attach == Some(0) {
                // First attach to a genuinely orphaned context restored from
                // `a2a-contexts.json` (zero other live clients attached): stop
                // any orphaned turn, pending `ask_user_choice`, queued work, or
                // child subagents left behind by an abrupt prior exit before
                // admitting a new turn. When another client is already attached
                // (e.g. a concurrent A2A server sharing `agent_dir`), never
                // abort its active work.
                stop_task_work(&self.link, &active, None)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
            }
            if let Some(context) = self.state().contexts.get_mut(key) {
                context.restored_needs_reconcile = false;
            }
        }
        Ok(active)
    }

    /// `CancelTask`: a queued task settles CANCELED at once. A running one
    /// gets its session stopped and settles CANCELED, or FAILED when the
    /// stop failed. A repeated cancel while the stop runs waits for it and
    /// answers the same task.
    async fn cancel_task(
        self: &Arc<Self>,
        task_id: &str,
        include_trace: bool,
    ) -> Result<Task, A2aError> {
        let stop = {
            let mut guard = self.state();
            let state = &mut *guard;
            match state.tasks.state(task_id) {
                None => return Err(A2aError::TaskNotFound),
                Some(task_state) if task_state.is_terminal() => {
                    return Err(A2aError::TaskNotCancelable)
                }
                Some(_) => {}
            }
            let key = state.tasks.context(task_id).expect("the task exists");
            let context = state.contexts.get_mut(key).expect("contexts stay");
            match context
                .running
                .as_mut()
                .filter(|running| running.task_id == task_id)
            {
                Some(running) if running.cancel_requested => None,
                Some(running) => {
                    running.cancel_requested = true;
                    Some((
                        context.active_session_id.clone(),
                        running.admission_id.clone(),
                        running
                            .pending_choices
                            .drain(..)
                            .map(|choice| choice.choice_id)
                            .collect::<Vec<_>>(),
                    ))
                }
                None => {
                    state
                        .tasks
                        .settle(task_id, TaskState::Canceled, None)
                        .ok_or(A2aError::TaskNotCancelable)?;
                    return state
                        .tasks
                        .snapshot(task_id, None, include_trace)
                        .ok_or(A2aError::TaskNotCancelable);
                }
            }
        };
        let Some((session, admission_id, pending_choice_ids)) = stop else {
            // A stop is already running: answer the task it settles.
            let mut status_watch = self
                .state()
                .tasks
                .status_watch(task_id)
                .ok_or(A2aError::TaskNotFound)?;
            let _ = status_watch
                .wait_for(|(state, _)| state.is_terminal())
                .await;
            return self
                .state()
                .tasks
                .snapshot(task_id, None, include_trace)
                .ok_or(A2aError::TaskNotFound);
        };
        // Detached, so a client that drops the request cannot drop the verdict
        // the task flow is waiting for.
        let server = Arc::clone(self);
        let task = task_id.to_string();
        let stop = tokio::spawn(async move {
            for choice_id in pending_choice_ids {
                let _ = server
                    .link
                    .request(DaemonCommand::AnswerUserChoice {
                        id: None,
                        active_session_id: session.clone(),
                        choice_id,
                        index: None,
                        cancel: Some(true),
                        rest: Map::default(),
                    })
                    .await;
            }
            let (state, error) =
                match stop_task_work(&server.link, &session, Some(&admission_id)).await {
                    Ok(()) => (TaskState::Canceled, None),
                    Err(error) => (
                        TaskState::Failed,
                        Some(format!("the cancel did not complete: {error:#}")),
                    ),
                };
            let mut guard = server.state();
            guard.tasks.settle(&task, state, error)?;
            guard.tasks.snapshot(&task, None, include_trace)
        });
        stop.await.ok().flatten().ok_or(A2aError::TaskNotCancelable)
    }

    /// Refuse new tasks, then stop every live task and wait until each
    /// settled (the server is exiting).
    pub(crate) async fn cancel_all(self: &Arc<Self>) {
        let live = {
            let mut state = self.state();
            state.shutting_down = true;
            state.tasks.live_ids()
        };
        futures::future::join_all(live.iter().map(|task_id| self.cancel_task(task_id, false)))
            .await;
    }
}

fn tool_execution_update_payload(event: &Value) -> Option<Value> {
    let tool_call_id = event
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = event
        .get("partialResult")
        .and_then(|res| res.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .filter(|chunk| !chunk.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|joined| !joined.is_empty())?;
    Some(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "status": "in_progress",
        "content": [{
            "type": "content",
            "content": { "type": "text", "text": text },
        }],
    }))
}

fn trace_update_kind(event_type: &str, update: &AcpSessionUpdate) -> Option<&'static str> {
    match update {
        AcpSessionUpdate::AgentMessageChunk { .. } => None,
        AcpSessionUpdate::AgentThoughtChunk { .. } => Some("thinking_delta"),
        AcpSessionUpdate::ToolCall { .. } => Some(if event_type == "bash_start" {
            "bash_start"
        } else {
            "tool_execution_start"
        }),
        AcpSessionUpdate::ToolCallUpdate { .. } => Some(match event_type {
            "bash_output" => "bash_output",
            "bash_end" => "bash_end",
            "tool_execution_update" => "tool_execution_update",
            _ => "tool_execution_end",
        }),
        AcpSessionUpdate::SessionInfoUpdate { .. } => Some(match event_type {
            "rlm_child_update" => "rlm_child_update",
            "goal_update" => "goal_update",
            "compaction_end" => "compaction_end",
            "refine_complete" => "refine_complete",
            "refine_failed" => "refine_failed",
            _ => "session_info_update",
        }),
        AcpSessionUpdate::UserMessageChunk { .. } | AcpSessionUpdate::ConfigOptionUpdate { .. } => {
            None
        }
    }
}

/// Runs under an input pause, so notices that arrive meanwhile cannot hold
/// the idle wait or start a turn.
async fn stop_task_work(
    link: &Arc<DaemonLink>,
    session: &str,
    admission_id: Option<&str>,
) -> anyhow::Result<()> {
    // A failed retire still stops the work; its error is reported last.
    let retired = link
        .request_ok(DaemonCommand::RetireContinuations {
            id: None,
            active_session_id: session.to_string(),
            rest: Map::default(),
        })
        .await;
    let lease_key = uuid::Uuid::new_v4().to_string();
    let pause_id = acquire_session_input_pause(link, session, &lease_key).await?;
    let stopped = async {
        stop_session_work(link, session, admission_id).await?;
        link.request_ok(DaemonCommand::WaitForHeadlessCompletion {
            id: None,
            active_session_id: session.to_string(),
            wait_for_rlm_quiescence: Some(true),
            rest: Map::default(),
        })
        .await?;
        link.request_ok(DaemonCommand::ClearQueue {
            id: None,
            active_session_id: session.to_string(),
            rest: Map::default(),
        })
        .await
    }
    .await;
    let released = release_session_input_pause(link, session, &pause_id).await;
    stopped.and(released).and(retired)
}

fn prompt_command(session: &str, text: String, admission_id: String) -> DaemonCommand {
    DaemonCommand::PromptAndWait {
        id: None,
        active_session_id: session.to_string(),
        message: text,
        input: PromptInput {
            content: None,
            images: None,
            // A follow-up never joins a run already going (another client's
            // turn, a scheduled fire); it runs as its own delivery and still
            // resumes a post-abort queue suspension.
            streaming_behavior: Some(pa_types::daemon::StreamingBehavior::FollowUp),
            queue_if_busy: Some(true),
            expand_prompt_templates: None,
            source: None,
            agent_message_id: None,
            custom_message: None,
            queue_key: None,
            prefix_messages: None,
            admission_id: Some(admission_id),
            rlm_notice_nonce: None,
        },
        rest: Map::default(),
    }
}

/// A daemon answer as the task's outcome: the failure text on error.
fn settled_ok(
    response: Result<DaemonResponse, tokio::sync::oneshot::error::RecvError>,
) -> Result<(), String> {
    let response = response.map_err(|_| "the daemon connection closed".to_string())?;
    if response.success {
        Ok(())
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "the turn failed".to_string()))
    }
}

fn parse<T: serde::de::DeserializeOwned>(id: &Value, params: Value) -> Result<T, Value> {
    serde_json::from_value(params)
        .map_err(|error| jsonrpc::invalid_params(id, "params", &error.to_string()))
}

fn to_json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).expect("wire types serialize")
}

fn task_reply(id: &Value, task: &Task) -> Value {
    jsonrpc::response(id, &to_json(task))
}

/// A server-side refusal (JSON-RPC internal error) with an `ErrorInfo`
/// detail naming the reason.
fn server_error(id: &Value, reason: &str, message: &str) -> Value {
    jsonrpc::error_response(
        id,
        jsonrpc::INTERNAL_ERROR,
        message,
        Some(json!([{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": reason,
            "domain": "prime-agent",
        }])),
    )
}

fn task_not_found(id: &Value, task_id: &str) -> Value {
    jsonrpc::a2a_error(
        id,
        A2aError::TaskNotFound,
        Some(json!({ "taskId": task_id })),
    )
}

/// Serve `--mode a2a` until SIGINT/SIGTERM or the daemon connection closes.
///
/// # Errors
///
/// Fails before serving when the clients are invalid or the daemon
/// connect, the bind, or the minted token file write fails, and when the
/// daemon connection closes.
pub async fn run_daemon_attached_a2a_mode(options: A2aOptions) -> anyhow::Result<i32> {
    let clients = super::http::Clients::new(&options.clients)?;
    let link = Arc::new(DaemonLink::connect(&options.socket_path, "a2a").await?);
    let contexts_path = options.agent_dir.join(CONTEXTS_FILE_NAME);
    let server = Server::new(link, options.create, options.max_contexts, contexts_path);
    let listener =
        tokio::net::TcpListener::bind((options.bind_host.as_str(), options.bind_port)).await?;
    let bound = listener.local_addr()?;
    if !bound.ip().is_loopback() {
        eprintln!(
            "Warning: --mode a2a is listening on {bound}: the bearer token authenticates but does not encrypt; put TLS in front of it."
        );
    }
    // Written only once this run owns the address, named for it, and
    // removed at every graceful exit.
    let token_file = options.minted_token_dir.map(|dir| {
        let address = bound.ip().to_string().replace([':', '.'], "-");
        dir.join(format!("a2a-token-{}-{address}", bound.port()))
    });
    // A minted token is the only client's.
    if let Some((path, token)) = token_file.as_ref().zip(options.clients.values().next()) {
        write_private_file(path, token)?;
        eprintln!(
            "a2a: minted a bearer token for this run in {} (send \"Authorization: Bearer <token>\")",
            path.display()
        );
    }
    eprintln!("a2a: listening on http://{bound}");
    let serve = super::http::serve(
        listener,
        Arc::clone(&server),
        clients,
        options.product_version,
        options.public_url,
    );
    // The pump outlives the select: the exit's cancels need its responses.
    let mut pump = tokio::spawn({
        let server = Arc::clone(&server);
        async move { server.pump_events().await }
    });
    let outcome = tokio::select! {
        result = serve => result,
        _ = &mut pump => Err(anyhow::anyhow!("the daemon connection closed")),
        () = shutdown_signal() => Ok(()),
    };
    server.cancel_all().await;
    if let Some(path) = &token_file {
        let _ = std::fs::remove_file(path);
    }
    outcome.map(|()| 0)
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        },
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn is_no_session_create(create: &DaemonCommand) -> bool {
    matches!(
        create,
        DaemonCommand::Create {
            no_session: Some(true),
            ..
        }
    )
}

/// Load persisted contexts for durable A2A servers; `--no-session` runs are
/// ephemeral and skip reading or mutating `a2a-contexts.json` so restored
/// `session_path` entries never collide with `no_session: Some(true)`.
fn load_initial_contexts(
    create: &DaemonCommand,
    path: &std::path::Path,
) -> (HashMap<ContextKey, Context>, bool) {
    if is_no_session_create(create) {
        return (HashMap::new(), true);
    }
    load_persisted_contexts(path)
}

/// Ensure every A2A-owned daemon session carries `executionMode: "a2a"`, so
/// the worker disables unobservable `rlm_heartbeat.create` calls even if a
/// caller constructed `A2aOptions` without populating `executionMode`.
fn ensure_a2a_execution_mode(mut create: DaemonCommand) -> DaemonCommand {
    if let DaemonCommand::Create { config, .. } = &mut create {
        if let Some(object) = config.get_or_insert_with(|| json!({})).as_object_mut() {
            object
                .entry("executionMode".to_string())
                .or_insert_with(|| json!("a2a"));
        }
    }
    create
}

/// Route one daemon session event frame into `state`.
fn apply_session_event(state: &mut State, frame: &Value) {
    let session = frame
        .get("activeSessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let event = frame.get("event").unwrap_or(&Value::Null);
    let message = event.get("message");
    let assistant = message
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        == Some("assistant");
    let Some(context) = state
        .sessions
        .get(session)
        .and_then(|key| state.contexts.get_mut(key))
    else {
        return;
    };
    let Some(running) = context.running.as_mut() else {
        return;
    };
    match event.get("type").and_then(Value::as_str) {
        Some("agent_start") => {
            let own = event.get("clientAdmissionId").and_then(Value::as_str)
                == Some(running.admission_id.as_str());
            running.started |= own;
            context.crediting = own
                || running.started
                    && event.get("continuation").and_then(Value::as_bool) == Some(true);
            if context.crediting {
                running.run_error = None;
            }
            return;
        }
        Some("agent_end") => {
            context.crediting = false;
            return;
        }
        // Choice requests can arrive from a background cell after `agent_end`
        // cleared `crediting` while `WaitForIdle` still waits for quiescence.
        // Gate on `running.started` so runs ahead of this task cannot hijack it,
        // and queue concurrent requests in FIFO order so a second request never
        // overwrites an unanswered earlier choice.
        Some("user_choice_requested") => {
            if running.started && !running.cancel_requested {
                let choice_id = event.get("choiceId").and_then(Value::as_str);
                let question = event.get("question").and_then(Value::as_str);
                let options: Option<Vec<String>> = event
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect()
                    })
                    .filter(|items: &Vec<String>| !items.is_empty());
                if let (Some(choice_id), Some(question), Some(options)) =
                    (choice_id, question, options)
                {
                    if !running
                        .pending_choices
                        .iter()
                        .any(|pending| pending.choice_id == choice_id)
                    {
                        let expose = running.pending_choices.is_empty();
                        running.pending_choices.push_back(PendingChoice {
                            choice_id: choice_id.to_string(),
                            question: question.to_string(),
                            options,
                        });
                        if expose {
                            let front =
                                running.pending_choices.front().expect("just pushed choice");
                            let task_id = running.task_id.as_str();
                            if !state.tasks.require_input(
                                task_id,
                                &front.choice_id,
                                &front.question,
                                &front.options,
                            ) {
                                running.pending_choices.pop_back();
                            }
                        }
                    }
                }
            }
            return;
        }
        // Settlement removes the matching choiceId; if it was the exposed front
        // choice, advance to the next queued choice (staying INPUT_REQUIRED) or
        // resume WORKING once no pending choices remain.
        Some("user_choice_settled") => {
            if let Some(settled_id) = event.get("choiceId").and_then(Value::as_str) {
                if let Some(pos) = running
                    .pending_choices
                    .iter()
                    .position(|pending| pending.choice_id == settled_id)
                {
                    running.pending_choices.remove(pos);
                    if pos == 0 {
                        let task_id = running.task_id.as_str();
                        if let Some(next) = running.pending_choices.front() {
                            if !state.tasks.require_input(
                                task_id,
                                &next.choice_id,
                                &next.question,
                                &next.options,
                            ) {
                                running.pending_choices.clear();
                            }
                        } else {
                            state.tasks.resume_working(task_id);
                        }
                    }
                }
            }
            return;
        }
        // Child updates can arrive after `agent_end` while `WaitForIdle`
        // waits for RLM quiescence.
        Some("rlm_child_update") if running.started => {
            let task_id = running.task_id.as_str();
            for update in wire_updates(event, &mut running.wire_state) {
                if let Some(kind) = trace_update_kind("rlm_child_update", &update) {
                    state
                        .tasks
                        .trace_update(task_id, kind, update.to_bare_value());
                }
            }
            return;
        }
        _ if !context.crediting => return,
        _ => {}
    }
    let task_id = running.task_id.as_str();
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mapped = wire_updates(event, &mut running.wire_state);
    if mapped.is_empty() && event_type == "tool_execution_update" {
        if let Some(payload) = tool_execution_update_payload(event) {
            state
                .tasks
                .trace_update(task_id, "tool_execution_update", payload);
        }
    } else {
        for update in mapped {
            if let Some(kind) = trace_update_kind(event_type, &update) {
                state
                    .tasks
                    .trace_update(task_id, kind, update.to_bare_value());
            }
        }
    }
    match event.get("type").and_then(Value::as_str) {
        Some("turn_end") => {
            let failed = message
                .filter(|message| {
                    message.get("stopReason").and_then(Value::as_str) == Some("error")
                })
                .map(|message| {
                    message
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .unwrap_or("the turn failed")
                });
            if let Some(error) = event.get("error").and_then(Value::as_str).or(failed) {
                running.run_error = Some(error.to_string());
            }
        }
        Some("message_start") if assistant => state.tasks.assistant_message_start(task_id),
        Some("message_update") => {
            let stream = event.get("assistantMessageEvent");
            if stream
                .and_then(|stream| stream.get("type"))
                .and_then(Value::as_str)
                == Some("text_delta")
            {
                if let Some(delta) = stream
                    .and_then(|stream| stream.get("delta"))
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    state.tasks.text_delta(task_id, delta);
                }
            }
        }
        Some("message_end") if assistant => {
            let text: String = message
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect();
            state.tasks.assistant_message_end(task_id, &text);
            if let Some((usage, cost_delta)) = extract_assistant_usage(event) {
                if let Some(delta) = cost_delta {
                    running.cumulative_cost_usd += delta;
                    running.has_cost = true;
                }
                let cumulative_cost = running.has_cost.then_some(running.cumulative_cost_usd);
                let mut payload = json!({
                    "sessionUpdate": "usage_update",
                    "used": usage.total_tokens,
                    "inputTokens": usage.input_tokens,
                    "outputTokens": usage.output_tokens,
                });
                if let Some(amount) = cumulative_cost {
                    payload["cost"] = json!({ "amount": amount, "currency": "USD" });
                }
                state.tasks.trace_update(task_id, "usage", payload);
                state.tasks.record_usage(task_id, usage, cumulative_cost);
            }
        }
        _ => {}
    }
}

fn contexts_lock_path(path: &std::path::Path) -> PathBuf {
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

/// Exclusive cross-process OS file lock guarding read-modify-write updates to
/// `a2a-contexts.json`.
struct ContextsFileLock(std::fs::File);

impl ContextsFileLock {
    fn acquire(path: &std::path::Path) -> anyhow::Result<Self> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        pa_core::platform::perms::create_dir_all_private(parent)?;
        let lock_path = contexts_lock_path(path);
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let file = options.open(&lock_path)?;
        pa_core::platform::perms::restrict_open_file(&file)?;
        pa_core::platform::lock_exclusive(&file)?;
        Ok(Self(file))
    }
}

impl Drop for ContextsFileLock {
    fn drop(&mut self) {
        let _ = pa_core::platform::unlock_file(&self.0);
    }
}

fn read_persisted_contexts_locked(
    path: &std::path::Path,
) -> Result<Option<PersistedContexts>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let parsed: PersistedContexts = serde_json::from_str(&raw)
        .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
    if parsed.version != CONTEXTS_FILE_VERSION {
        return Err(format!(
            "unsupported {} version {}",
            path.display(),
            parsed.version
        ));
    }
    Ok(Some(parsed))
}

fn snapshot_persisted_contexts(contexts: &HashMap<ContextKey, Context>) -> PersistedContexts {
    let mut out = PersistedContexts {
        version: CONTEXTS_FILE_VERSION,
        contexts: BTreeMap::new(),
    };
    for (key, context) in contexts {
        if let Some(session_file) = context.session_file.as_deref().filter(|s| !s.is_empty()) {
            out.contexts
                .entry(key.client.clone())
                .or_default()
                .insert(key.id.clone(), session_file.to_string());
        }
    }
    out
}

/// Load persisted `(client, contextId) -> session_file` entries from disk.
/// Missing file returns empty with persistence enabled. Stale/missing session
/// files are pruned gracefully under the cross-process file lock. Corrupt or
/// unreadable files warn, start empty, and return `persist_blocked = true` so
/// the existing file is never silently clobbered.
fn load_persisted_contexts(path: &std::path::Path) -> (HashMap<ContextKey, Context>, bool) {
    let lock_path = contexts_lock_path(path);
    if matches!(
        std::fs::metadata(path),
        Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
    ) && matches!(
        std::fs::metadata(&lock_path),
        Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
    ) {
        return (HashMap::new(), false);
    }
    let _lock = match ContextsFileLock::acquire(path) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!(
                "a2a: warning: could not lock {}: {error:#}; starting with empty context map (file left untouched)",
                path.display()
            );
            return (HashMap::new(), true);
        }
    };
    let parsed = match read_persisted_contexts_locked(path) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return (HashMap::new(), false),
        Err(message) => {
            eprintln!(
                "a2a: warning: {message}; starting with empty context map (file left untouched)"
            );
            return (HashMap::new(), true);
        }
    };
    let mut contexts = HashMap::new();
    let mut pruned = false;
    for (client, entries) in parsed.contexts {
        for (context_id, session_file) in entries {
            if context_id.is_empty()
                || session_file.is_empty()
                || !std::path::Path::new(&session_file).is_file()
            {
                pruned = true;
                continue;
            }
            contexts.insert(
                ContextKey {
                    client: client.clone(),
                    id: context_id,
                },
                Context {
                    active_session_id: String::new(),
                    session_file: Some(session_file),
                    running: None,
                    crediting: false,
                    turn: Arc::default(),
                    restored_needs_reconcile: true,
                },
            );
        }
    }
    if pruned {
        let cleaned = snapshot_persisted_contexts(&contexts);
        if let Err(error) = write_persisted_contexts(path, &cleaned) {
            eprintln!(
                "a2a: warning: could not prune stale entries in {}: {error:#}",
                path.display()
            );
        }
    }
    (contexts, false)
}

/// Merge one `(client, contextId) -> session_file` update into `path` under
/// the cross-process file lock so independent `--mode a2a` servers sharing an
/// `agent_dir` preserve each other's persisted mappings.
fn merge_persisted_context(
    path: &std::path::Path,
    key: &ContextKey,
    session_file: Option<&str>,
) -> anyhow::Result<()> {
    let _lock = ContextsFileLock::acquire(path)?;
    let mut persisted = match read_persisted_contexts_locked(path) {
        Ok(Some(existing)) => existing,
        Ok(None) => PersistedContexts {
            version: CONTEXTS_FILE_VERSION,
            contexts: BTreeMap::new(),
        },
        Err(message) => anyhow::bail!("{message} (file left untouched)"),
    };
    if let Some(session_file) = session_file.filter(|s| !s.is_empty()) {
        persisted
            .contexts
            .entry(key.client.clone())
            .or_default()
            .insert(key.id.clone(), session_file.to_string());
    } else if let Some(client_entries) = persisted.contexts.get_mut(&key.client) {
        client_entries.remove(&key.id);
        if client_entries.is_empty() {
            persisted.contexts.remove(&key.client);
        }
    }
    write_persisted_contexts(path, &persisted)
}

fn write_persisted_contexts(
    path: &std::path::Path,
    persisted: &PersistedContexts,
) -> anyhow::Result<()> {
    let serialized = format!("{}\n", serde_json::to_string_pretty(persisted)?);
    write_private_file_atomic(path, &serialized)
}

/// Write `token` to an owner-only file (created private, never widened).
fn write_private_file(path: &std::path::Path, token: &str) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let mut file = options.open(path)?;
    pa_core::platform::perms::restrict_open_file(&file)?;
    file.write_all(format!("{token}\n").as_bytes())?;
    Ok(())
}

/// Atomically write `content` to an owner-only file via a sibling temp file
/// (`0600` on Unix) and rename.
fn write_private_file_atomic(path: &std::path::Path, content: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    pa_core::platform::perms::create_dir_all_private(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(CONTEXTS_FILE_NAME);
    let temp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let written = (|| -> anyhow::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        pa_core::platform::perms::restrict_open_file(&file)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = pa_core::platform::rename_onto(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_contexts_round_trip_prune_stale_and_enforce_private_mode() {
        let dir = tempfile::TempDir::new().unwrap();
        let contexts_path = dir.path().join(CONTEXTS_FILE_NAME);
        let live_session = dir.path().join("live.jsonl");
        let missing_session = dir.path().join("gone.jsonl");
        std::fs::write(&live_session, "{}\n").unwrap();

        let mut persisted = PersistedContexts {
            version: CONTEXTS_FILE_VERSION,
            contexts: BTreeMap::new(),
        };
        persisted
            .contexts
            .entry("alice".into())
            .or_default()
            .insert("ctx-1".into(), live_session.to_string_lossy().to_string());
        persisted.contexts.entry("bob".into()).or_default().insert(
            "ctx-1".into(),
            missing_session.to_string_lossy().to_string(),
        );
        write_persisted_contexts(&contexts_path, &persisted).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&contexts_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let (loaded, persist_blocked) = load_persisted_contexts(&contexts_path);
        assert!(!persist_blocked);
        assert_eq!(loaded.len(), 1);
        let alice_key = ContextKey {
            client: "alice".into(),
            id: "ctx-1".into(),
        };
        assert_eq!(
            loaded[&alice_key].session_file.as_deref(),
            Some(live_session.to_string_lossy().as_ref())
        );
        // Stale entry was pruned from disk too.
        let reloaded_raw: PersistedContexts =
            serde_json::from_str(&std::fs::read_to_string(&contexts_path).unwrap()).unwrap();
        assert!(!reloaded_raw.contexts.contains_key("bob"));
    }

    #[test]
    fn corrupt_or_unsupported_contexts_file_starts_empty_without_clobbering() {
        let dir = tempfile::TempDir::new().unwrap();
        let contexts_path = dir.path().join(CONTEXTS_FILE_NAME);
        std::fs::write(&contexts_path, "{ not valid json").unwrap();
        let (loaded, persist_blocked) = load_persisted_contexts(&contexts_path);
        assert!(loaded.is_empty());
        assert!(persist_blocked);
        assert_eq!(
            std::fs::read_to_string(&contexts_path).unwrap(),
            "{ not valid json"
        );

        let future = dir.path().join("future.json");
        std::fs::write(&future, r#"{"version":99,"contexts":{}}"#).unwrap();
        let (loaded, persist_blocked) = load_persisted_contexts(&future);
        assert!(loaded.is_empty());
        assert!(persist_blocked);
        assert_eq!(
            std::fs::read_to_string(&future).unwrap(),
            r#"{"version":99,"contexts":{}}"#
        );
    }

    #[test]
    fn ensure_a2a_execution_mode_stamps_a2a_when_absent() {
        let create = DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: None,
            name: None,
            config: Some(json!({ "cwd": "/tmp" })),
            telemetry_disabled: None,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: Map::default(),
        };
        let stamped = ensure_a2a_execution_mode(create);
        let DaemonCommand::Create { config, .. } = stamped else {
            panic!("expected Create");
        };
        assert_eq!(config.unwrap()["executionMode"], "a2a");
    }

    #[test]
    fn merge_persisted_context_preserves_peer_servers_and_serializes_concurrent_writers() {
        let dir = tempfile::TempDir::new().unwrap();
        let contexts_path = dir.path().join(CONTEXTS_FILE_NAME);

        // Simulate multiple concurrent `--mode a2a` servers sharing one
        // `agent_dir` writing distinct context mappings at the same time.
        let writer_count = 8usize;
        let mut handles = Vec::new();
        for idx in 0..writer_count {
            let path = contexts_path.clone();
            let session_file = dir.path().join(format!("session-{idx}.jsonl"));
            std::fs::write(&session_file, "{}\n").unwrap();
            let session_str = session_file.to_string_lossy().to_string();
            handles.push(std::thread::spawn(move || {
                let key = ContextKey {
                    client: format!("client-{}", idx % 3),
                    id: format!("ctx-{idx}"),
                };
                merge_persisted_context(&path, &key, Some(&session_str)).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let (loaded, persist_blocked) = load_persisted_contexts(&contexts_path);
        assert!(!persist_blocked);
        assert_eq!(loaded.len(), writer_count);
        for idx in 0..writer_count {
            let key = ContextKey {
                client: format!("client-{}", idx % 3),
                id: format!("ctx-{idx}"),
            };
            let expected = dir.path().join(format!("session-{idx}.jsonl"));
            assert_eq!(
                loaded[&key].session_file.as_deref(),
                Some(expected.to_string_lossy().as_ref())
            );
        }

        // Updating one key preserves every peer server's mapping.
        let replacement = dir.path().join("session-0-replaced.jsonl");
        std::fs::write(&replacement, "{}\n").unwrap();
        merge_persisted_context(
            &contexts_path,
            &ContextKey {
                client: "client-0".into(),
                id: "ctx-0".into(),
            },
            Some(&replacement.to_string_lossy()),
        )
        .unwrap();
        let (reloaded, persist_blocked) = load_persisted_contexts(&contexts_path);
        assert!(!persist_blocked);
        assert_eq!(reloaded.len(), writer_count);
        assert_eq!(
            reloaded[&ContextKey {
                client: "client-0".into(),
                id: "ctx-0".into(),
            }]
                .session_file
                .as_deref(),
            Some(replacement.to_string_lossy().as_ref())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(contexts_lock_path(&contexts_path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // A corrupt file introduced on disk later must not be clobbered.
        std::fs::write(&contexts_path, "{ corrupt").unwrap();
        let err = merge_persisted_context(
            &contexts_path,
            &ContextKey {
                client: "client-0".into(),
                id: "ctx-extra".into(),
            },
            Some(&replacement.to_string_lossy()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("file left untouched"));
        assert_eq!(
            std::fs::read_to_string(&contexts_path).unwrap(),
            "{ corrupt"
        );
    }

    #[test]
    fn user_choice_requested_after_agent_end_transitions_task_to_input_required() {
        let key = ContextKey {
            client: "alice".into(),
            id: "ctx-1".into(),
        };
        let session_id = "sess-1".to_string();
        let task_id = "task-1".to_string();
        let admission_id = "a2a-admission:test".to_string();

        let mut state = State::default();
        state.tasks.admit(
            &task_id,
            "alice",
            Message {
                message_id: "msg-1".into(),
                context_id: Some("ctx-1".into()),
                task_id: Some(task_id.clone()),
                role: Role::User,
                parts: vec![super::super::types::Part::text("run background choice")],
                metadata: None,
            },
        );
        assert!(state.tasks.start(&task_id));
        state.sessions.insert(session_id.clone(), key.clone());
        state.contexts.insert(
            key.clone(),
            Context {
                active_session_id: session_id.clone(),
                session_file: None,
                running: Some(Running {
                    task_id: task_id.clone(),
                    admission_id: admission_id.clone(),
                    cancel_requested: false,
                    run_error: None,
                    started: false,
                    pending_choices: VecDeque::new(),
                    wire_state: WireMappingState::default(),
                    cumulative_cost_usd: 0.0,
                    has_cost: false,
                }),
                crediting: false,
                turn: Arc::default(),
                restored_needs_reconcile: false,
            },
        );

        // Before this task's `agent_start` (`started == false`), a stray
        // `user_choice_requested` from a prior run must not hijack the task.
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": {
                    "type": "user_choice_requested",
                    "choiceId": "stale-choice",
                    "question": "Stale?",
                    "options": ["A", "B"],
                }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::Working));
        assert!(state.contexts[&key]
            .running
            .as_ref()
            .unwrap()
            .pending_choices
            .is_empty());

        // Task's own turn starts and ends, clearing `crediting` while
        // `WaitForIdle` still waits for background cells to settle.
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": {
                    "type": "agent_start",
                    "clientAdmissionId": admission_id,
                }
            }),
        );
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": { "type": "agent_end" }
            }),
        );
        assert!(!state.contexts[&key].crediting);
        assert!(state.contexts[&key].running.as_ref().unwrap().started);

        // A background cell now calls `rlm.ask_user_choice` after `agent_end`.
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": {
                    "type": "user_choice_requested",
                    "choiceId": "bg-choice-1",
                    "question": "Continue background job?",
                    "options": ["Yes", "No"],
                }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::InputRequired));
        let pending = state.contexts[&key]
            .running
            .as_ref()
            .unwrap()
            .pending_choices
            .front()
            .expect("pending choice recorded after agent_end");
        assert_eq!(pending.choice_id, "bg-choice-1");
        assert_eq!(pending.options, vec!["Yes".to_string(), "No".to_string()]);

        // Settling the choice resumes WORKING.
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": {
                    "type": "user_choice_settled",
                    "choiceId": "bg-choice-1",
                }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::Working));
        assert!(state.contexts[&key]
            .running
            .as_ref()
            .unwrap()
            .pending_choices
            .is_empty());

        // Once cancellation has been requested, late choice requests are ignored.
        state
            .contexts
            .get_mut(&key)
            .unwrap()
            .running
            .as_mut()
            .unwrap()
            .cancel_requested = true;
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": {
                    "type": "user_choice_requested",
                    "choiceId": "bg-choice-2",
                    "question": "Ignored after cancel?",
                    "options": ["Yes", "No"],
                }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::Working));
        assert!(state.contexts[&key]
            .running
            .as_ref()
            .unwrap()
            .pending_choices
            .is_empty());
    }

    #[test]
    fn multiple_concurrent_user_choice_requests_queue_fifo_and_advance_on_settlement() {
        let key = ContextKey {
            client: "alice".into(),
            id: "ctx-multi".into(),
        };
        let session_id = "sess-multi".to_string();
        let task_id = "task-multi".to_string();
        let admission_id = "a2a-admission:multi".to_string();

        let mut state = State::default();
        state.tasks.admit(
            &task_id,
            "alice",
            Message {
                message_id: "msg-1".into(),
                context_id: Some("ctx-multi".into()),
                task_id: Some(task_id.clone()),
                role: Role::User,
                parts: vec![super::super::types::Part::text("concurrent choices")],
                metadata: None,
            },
        );
        assert!(state.tasks.start(&task_id));
        state.sessions.insert(session_id.clone(), key.clone());
        state.contexts.insert(
            key.clone(),
            Context {
                active_session_id: session_id.clone(),
                session_file: None,
                running: Some(Running {
                    task_id: task_id.clone(),
                    admission_id,
                    cancel_requested: false,
                    run_error: None,
                    started: true,
                    pending_choices: VecDeque::new(),
                    wire_state: WireMappingState::default(),
                    cumulative_cost_usd: 0.0,
                    has_cost: false,
                }),
                crediting: true,
                turn: Arc::default(),
                restored_needs_reconcile: false,
            },
        );
        let status_watch = state.tasks.status_watch(&task_id).unwrap();

        // Three distinct choice requests arrive before any is answered.
        for (cid, question, opts) in [
            ("c1", "First?", json!(["A", "B"])),
            ("c2", "Second?", json!(["C", "D"])),
            ("c3", "Third?", json!(["E", "F"])),
        ] {
            apply_session_event(
                &mut state,
                &json!({
                    "activeSessionId": session_id,
                    "event": {
                        "type": "user_choice_requested",
                        "choiceId": cid,
                        "question": question,
                        "options": opts,
                    }
                }),
            );
        }

        // Only the first choice is exposed; c2 and c3 stay queued behind it.
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::InputRequired));
        let seq_after_first = status_watch.borrow().1;
        let snapshot = state.tasks.snapshot(&task_id, None, false).unwrap();
        let status_msg = snapshot.status.message.expect("status message");
        assert_eq!(status_msg.parts[0].text.as_deref(), Some("First?"));
        assert_eq!(
            status_msg.parts[1]
                .data
                .as_ref()
                .and_then(|d| d.get("choiceId"))
                .and_then(Value::as_str),
            Some("c1")
        );

        // An out-of-order settlement of queued c2 removes it without disturbing c1.
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": { "type": "user_choice_settled", "choiceId": "c2" }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::InputRequired));
        assert_eq!(
            state.contexts[&key]
                .running
                .as_ref()
                .unwrap()
                .pending_choices
                .iter()
                .map(|c| c.choice_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c1", "c3"]
        );

        // Settling c1 advances directly to c3 in INPUT_REQUIRED (and bumps status_seq).
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": { "type": "user_choice_settled", "choiceId": "c1" }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::InputRequired));
        assert!(status_watch.borrow().1 > seq_after_first);
        let snapshot = state.tasks.snapshot(&task_id, None, false).unwrap();
        let status_msg = snapshot.status.message.expect("status message for c3");
        assert_eq!(status_msg.parts[0].text.as_deref(), Some("Third?"));
        assert_eq!(
            status_msg.parts[1]
                .data
                .as_ref()
                .and_then(|d| d.get("choiceId"))
                .and_then(Value::as_str),
            Some("c3")
        );

        // Settling the final choice c3 resumes WORKING.
        apply_session_event(
            &mut state,
            &json!({
                "activeSessionId": session_id,
                "event": { "type": "user_choice_settled", "choiceId": "c3" }
            }),
        );
        assert_eq!(state.tasks.state(&task_id), Some(TaskState::Working));
        assert!(state.contexts[&key]
            .running
            .as_ref()
            .unwrap()
            .pending_choices
            .is_empty());
    }

    #[test]
    fn no_session_server_skips_persisted_contexts_without_touching_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let contexts_path = dir.path().join(CONTEXTS_FILE_NAME);
        let live_session = dir.path().join("live.jsonl");
        let stale_session = dir.path().join("missing.jsonl");
        std::fs::write(&live_session, "{}\n").unwrap();

        let mut persisted = PersistedContexts {
            version: CONTEXTS_FILE_VERSION,
            contexts: BTreeMap::new(),
        };
        persisted
            .contexts
            .entry("alice".into())
            .or_default()
            .insert(
                "ctx-live".into(),
                live_session.to_string_lossy().to_string(),
            );
        persisted.contexts.entry("bob".into()).or_default().insert(
            "ctx-stale".into(),
            stale_session.to_string_lossy().to_string(),
        );
        write_persisted_contexts(&contexts_path, &persisted).unwrap();
        let before = std::fs::read_to_string(&contexts_path).unwrap();

        let no_session_create = DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: Some(true),
            name: None,
            config: None,
            telemetry_disabled: None,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: Map::default(),
        };
        let (contexts, persist_blocked) = load_initial_contexts(&no_session_create, &contexts_path);
        assert!(contexts.is_empty());
        assert!(persist_blocked);
        assert_eq!(std::fs::read_to_string(&contexts_path).unwrap(), before);

        let durable_create = DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: Some(false),
            name: None,
            config: None,
            telemetry_disabled: None,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: Map::default(),
        };
        let (contexts, persist_blocked) = load_initial_contexts(&durable_create, &contexts_path);
        assert!(!persist_blocked);
        assert_eq!(contexts.len(), 1);
    }

    #[test]
    fn apply_session_event_routes_trace_v1_thinking_tools_bash_children_and_usage() {
        let mut state = State::default();
        let key = ContextKey {
            client: "alice".to_string(),
            id: "ctx-trace".to_string(),
        };
        let message = Message {
            message_id: "m-1".to_string(),
            context_id: Some("ctx-trace".to_string()),
            task_id: Some("t-trace".to_string()),
            role: Role::User,
            parts: vec![crate::a2a::types::Part::text("inspect")],
            metadata: None,
        };
        state.tasks.admit("t-trace", "alice", message);
        assert!(state.tasks.start("t-trace"));
        let (_, mut rx) = state.tasks.subscribe("t-trace", None, true).unwrap();
        state.sessions.insert("sess-1".to_string(), key.clone());
        state.contexts.insert(
            key,
            Context {
                active_session_id: "sess-1".to_string(),
                session_file: None,
                running: Some(Running {
                    task_id: "t-trace".to_string(),
                    admission_id: "adm-1".to_string(),
                    cancel_requested: false,
                    run_error: None,
                    started: false,
                    pending_choices: VecDeque::new(),
                    wire_state: WireMappingState::default(),
                    cumulative_cost_usd: 0.0,
                    has_cost: false,
                }),
                crediting: false,
                turn: Arc::default(),
                restored_needs_reconcile: false,
            },
        );

        let send = |state: &mut State, event: Value| {
            apply_session_event(
                state,
                &json!({ "activeSessionId": "sess-1", "event": event }),
            );
        };

        send(
            &mut state,
            json!({ "type": "agent_start", "clientAdmissionId": "adm-1" }),
        );
        send(
            &mut state,
            json!({ "type": "message_start", "message": { "role": "assistant" } }),
        );
        send(
            &mut state,
            json!({
                "type": "message_update",
                "message": { "role": "assistant" },
                "assistantMessageEvent": { "type": "thinking_delta", "delta": "thinking..." },
            }),
        );
        send(
            &mut state,
            json!({
                "type": "tool_execution_start",
                "toolCallId": "call-1",
                "toolName": "python_repl",
                "args": { "code": "print(42)" },
            }),
        );
        send(
            &mut state,
            json!({
                "type": "tool_execution_update",
                "toolCallId": "call-1",
                "partialResult": { "content": [{ "type": "text", "text": "42\n" }] },
            }),
        );
        send(
            &mut state,
            json!({
                "type": "tool_execution_end",
                "toolCallId": "call-1",
                "isError": false,
                "result": { "content": [{ "type": "text", "text": "42\n" }] },
            }),
        );
        send(
            &mut state,
            json!({ "type": "bash_start", "runId": "b-1", "command": "echo hi" }),
        );
        send(
            &mut state,
            json!({ "type": "bash_output", "runId": "b-1", "chunk": "hi\n" }),
        );
        send(
            &mut state,
            json!({ "type": "bash_end", "runId": "b-1", "exitCode": 0, "cancelled": false }),
        );
        send(
            &mut state,
            json!({
                "type": "message_update",
                "message": { "role": "assistant" },
                "assistantMessageEvent": { "type": "text_delta", "delta": "done" },
            }),
        );
        send(
            &mut state,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "done" }],
                    "usage": {
                        "input": 120,
                        "output": 30,
                        "cacheRead": 10,
                        "totalTokens": 160,
                        "cost": { "total": 0.0025 },
                    },
                },
            }),
        );
        send(&mut state, json!({ "type": "agent_end" }));
        send(
            &mut state,
            json!({
                "type": "rlm_child_update",
                "child": { "id": "child-1", "sessionName": "worker", "status": "completed" },
            }),
        );
        state.tasks.settle("t-trace", TaskState::Completed, None);

        let frames: Vec<StreamResponse> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let kinds: Vec<String> = frames
            .iter()
            .filter_map(|frame| match frame {
                StreamResponse::StatusUpdate(update) => update
                    .status
                    .message
                    .as_ref()?
                    .metadata
                    .as_ref()?
                    .get(crate::a2a::types::TRACE_V1_EXTENSION_URI)?
                    .get("kind")?
                    .as_str()
                    .map(str::to_string),
                StreamResponse::ArtifactUpdate(_) => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "thinking_delta",
                "tool_execution_start",
                "tool_execution_update",
                "tool_execution_end",
                "bash_start",
                "bash_output",
                "bash_end",
                "usage",
                "rlm_child_update",
            ]
        );

        let trace_snap = state.tasks.snapshot("t-trace", None, true).unwrap();
        let trace_artifact = trace_snap
            .artifacts
            .unwrap()
            .into_iter()
            .find(|artifact| artifact.name == "trace")
            .expect("trace artifact present for trace-v1 client");
        let data = trace_artifact.parts[0].data.as_ref().unwrap();
        assert_eq!(data["usage"]["inputTokens"], 120);
        assert_eq!(data["usage"]["outputTokens"], 30);
        assert_eq!(data["usage"]["cachedReadTokens"], 10);
        assert_eq!(data["usage"]["totalTokens"], 160);
        assert_eq!(data["usage"]["costUsd"], 0.0025);

        let default_snap = state.tasks.snapshot("t-trace", None, false).unwrap();
        assert!(
            default_snap
                .artifacts
                .unwrap()
                .iter()
                .all(|artifact| artifact.name == "response"),
            "non-extension snapshot must omit trace artifact"
        );
    }
}
