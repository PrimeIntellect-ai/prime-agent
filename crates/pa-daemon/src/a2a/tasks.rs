//! The task table: one entry per A2A task, its lifecycle, its reply, and
//! its stream subscribers. Every mutation runs under the server's state
//! lock and publishes in the same step, so a subscriber that snapshots
//! and subscribes under that lock sees every later frame exactly once.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};

use super::types::{
    Artifact, AssistantUsage, ListTasksParams, ListTasksResponse, Message, Part, Role,
    StreamResponse, Task, TaskArtifactUpdateEvent, TaskState, TaskStatus, TaskStatusUpdateEvent,
    TaskTraceUsage, TRACE_V1_EXTENSION_URI,
};

/// Terminal tasks kept readable through `GetTask`/`ListTasks`; older ones
/// are dropped at the settle that pushes them out.
const RETAINED_TERMINAL_TASKS: usize = 256;
/// Frames one subscriber may fall behind before its stream ends.
const STREAM_CAPACITY: usize = 1024;
const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 100;

/// A context as the server keys it: each client names its contexts in its
/// own namespace, so one `contextId` from two clients is two conversations.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContextKey {
    pub client: String,
    pub id: String,
}

struct TaskEntry {
    /// The client that created the task's context owns the task.
    context: ContextKey,
    state: TaskState,
    user_message: Message,
    reply_message_id: String,
    /// The final reply: the turn's assistant messages, blank-line joined.
    reply: String,
    /// The text of the assistant message that is streaming now; it joins
    /// the reply even when the message never finishes (a failure, a cancel).
    open: Option<String>,
    /// The artifact text the streams received so far (the live chunks);
    /// a live task's snapshot carries it, so later chunks append to it.
    streamed: String,
    /// An assistant message started after streamed text: the next chunk
    /// opens with a blank line.
    separator: bool,
    /// The status message (FAILED error or `INPUT_REQUIRED` prompt).
    status_message: Option<Message>,
    updated_at: u64,
    /// Monotonic counter bumped on every status transition.
    status_seq: u64,
    /// Accumulated token usage & cost for the `trace-v1` extension.
    trace_usage: Option<TaskTraceUsage>,
    /// Final `trace` artifact stored on settle (exposed only to `trace-v1` clients).
    trace_artifact: Option<Artifact>,
    /// Core A2A 1.0 stream; dropped at settle so receivers drain and end.
    stream: Option<broadcast::Sender<StreamResponse>>,
    /// Dedicated `trace-v1` stream carrying core and trace frames in order so
    /// trace bursts cannot overflow or lag default subscribers.
    trace_stream: Option<broadcast::Sender<StreamResponse>>,
    status_watch: watch::Sender<(TaskState, u64)>,
}

impl TaskEntry {
    fn publish(&self, frame: StreamResponse) {
        if let Some(trace_stream) = &self.trace_stream {
            if trace_stream.receiver_count() > 0 {
                let _ = trace_stream.send(frame.clone());
            }
        }
        if let Some(stream) = &self.stream {
            if stream.receiver_count() > 0 {
                let _ = stream.send(frame);
            }
        }
    }

    fn publish_trace(&self, frame: StreamResponse) {
        if let Some(trace_stream) = &self.trace_stream {
            if trace_stream.receiver_count() > 0 {
                let _ = trace_stream.send(frame);
            }
        }
    }

    fn artifact(id: &str, text: String) -> Artifact {
        Artifact {
            artifact_id: format!("{id}-response"),
            name: "response".to_string(),
            parts: vec![Part::text(text)],
            metadata: None,
        }
    }

    fn build_trace_artifact(id: &str, usage: Option<&TaskTraceUsage>) -> Option<Artifact> {
        let usage = usage?;
        let mut payload = serde_json::Map::new();
        payload.insert(
            "usage".to_string(),
            serde_json::to_value(usage).expect("serializable TaskTraceUsage"),
        );
        let mut metadata = BTreeMap::new();
        metadata.insert(TRACE_V1_EXTENSION_URI.to_string(), json!({ "version": 1 }));
        Some(Artifact {
            artifact_id: format!("{id}-trace"),
            name: "trace".to_string(),
            parts: vec![Part::data(Value::Object(payload))],
            metadata: Some(metadata),
        })
    }

    fn status(&self) -> TaskStatus {
        TaskStatus {
            state: self.state,
            message: self.status_message.clone(),
            timestamp: crate::util::iso_from_unix_ms(self.updated_at),
        }
    }

    fn snapshot(
        &self,
        id: &str,
        history_length: Option<u32>,
        artifacts: bool,
        include_trace: bool,
    ) -> Task {
        let mut history = vec![self.user_message.clone()];
        if !self.reply.is_empty() {
            history.push(Message {
                message_id: self.reply_message_id.clone(),
                context_id: Some(self.context.id.clone()),
                task_id: Some(id.to_string()),
                role: Role::Agent,
                parts: vec![Part::text(self.reply.clone())],
                metadata: None,
            });
        }
        let keep = history_length.map_or(history.len(), |n| (n as usize).min(history.len()));
        history.drain(..history.len() - keep);
        Task {
            id: id.to_string(),
            context_id: self.context.id.clone(),
            status: self.status(),
            artifacts: artifacts.then(|| {
                let text = if self.state.is_terminal() {
                    &self.reply
                } else {
                    &self.streamed
                };
                let mut list = Vec::new();
                if !text.is_empty() {
                    list.push(Self::artifact(id, text.clone()));
                }
                if include_trace {
                    if let Some(trace) = &self.trace_artifact {
                        list.push(trace.clone());
                    }
                }
                list
            }),
            history,
        }
    }

    fn push_reply(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.reply.is_empty() {
            self.reply.push_str("\n\n");
        }
        self.reply.push_str(text);
    }

    fn publish_status(&mut self, id: &str, state: TaskState) {
        self.state = state;
        self.status_seq += 1;
        self.updated_at = crate::util::now_ms();
        self.publish(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: id.to_string(),
            context_id: self.context.id.clone(),
            status: self.status(),
        }));
        self.status_watch.send_replace((state, self.status_seq));
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SubscribeError {
    NotFound,
    Terminal,
}

pub struct Tasks {
    entries: HashMap<String, TaskEntry>,
    terminal_order: VecDeque<String>,
    /// This server run's id: page tokens carry it, so a token from an
    /// earlier run is refused instead of paging a different table.
    run: String,
}

impl Default for Tasks {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            terminal_order: VecDeque::new(),
            run: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
        }
    }
}

impl Tasks {
    /// Admit a SUBMITTED task for `message` (its ids already set), owned by
    /// `client`.
    pub fn admit(&mut self, id: &str, client: &str, message: Message) {
        let context = ContextKey {
            client: client.to_string(),
            id: message.context_id.clone().unwrap_or_default(),
        };
        self.entries.insert(
            id.to_string(),
            TaskEntry {
                context,
                state: TaskState::Submitted,
                user_message: message,
                reply_message_id: uuid::Uuid::new_v4().to_string(),
                reply: String::new(),
                open: None,
                streamed: String::new(),
                separator: false,
                status_message: None,
                updated_at: crate::util::now_ms(),
                status_seq: 0,
                trace_usage: None,
                trace_artifact: None,
                stream: Some(broadcast::channel(STREAM_CAPACITY).0),
                trace_stream: Some(broadcast::channel(STREAM_CAPACITY).0),
                status_watch: watch::channel((TaskState::Submitted, 0)).0,
            },
        );
    }

    pub fn state(&self, id: &str) -> Option<TaskState> {
        self.entries.get(id).map(|entry| entry.state)
    }

    pub fn context(&self, id: &str) -> Option<&ContextKey> {
        self.entries.get(id).map(|entry| &entry.context)
    }

    /// Whether the task exists and belongs to `client`.
    pub fn owned(&self, client: &str, id: &str) -> bool {
        self.context(id)
            .is_some_and(|context| context.client == client)
    }

    /// SUBMITTED -> WORKING. `false` when the task already settled (a
    /// cancel won the race).
    pub fn start(&mut self, id: &str) -> bool {
        match self.entries.get_mut(id) {
            Some(entry) if entry.state == TaskState::Submitted => {
                entry.publish_status(id, TaskState::Working);
                true
            }
            _ => false,
        }
    }

    /// Transition a live task into `TASK_STATE_INPUT_REQUIRED`, attaching
    /// the question text and structured `{ choiceId, question, options }`
    /// `Part::data` to `TaskStatus.message`.
    pub fn require_input(
        &mut self,
        id: &str,
        choice_id: &str,
        question: &str,
        options: &[String],
    ) -> bool {
        let Some(entry) = self.live(id) else {
            return false;
        };
        entry.status_message = Some(Message {
            message_id: uuid::Uuid::new_v4().to_string(),
            context_id: Some(entry.context.id.clone()),
            task_id: Some(id.to_string()),
            role: Role::Agent,
            parts: vec![
                Part::text(question),
                Part::data(serde_json::json!({
                    "choiceId": choice_id,
                    "question": question,
                    "options": options,
                })),
            ],
            metadata: None,
        });
        entry.publish_status(id, TaskState::InputRequired);
        true
    }

    /// `INPUT_REQUIRED` -> WORKING once a pending choice settles.
    pub fn resume_working(&mut self, id: &str) -> bool {
        match self.entries.get_mut(id) {
            Some(entry) if entry.state == TaskState::InputRequired => {
                entry.status_message = None;
                entry.publish_status(id, TaskState::Working);
                true
            }
            _ => false,
        }
    }

    /// Observes `(state, seq)` on every status transition.
    pub fn status_watch(&self, id: &str) -> Option<watch::Receiver<(TaskState, u64)>> {
        self.entries
            .get(id)
            .map(|entry| entry.status_watch.subscribe())
    }

    pub fn assistant_message_start(&mut self, id: &str) {
        if let Some(entry) = self.live(id) {
            entry.separator = !entry.streamed.is_empty();
            if let Some(unfinished) = entry.open.replace(String::new()) {
                entry.push_reply(&unfinished);
            }
        }
    }

    /// One streamed text delta: an artifact chunk for the live streams.
    pub fn text_delta(&mut self, id: &str, delta: &str) {
        let Some(entry) = self.live(id) else {
            return;
        };
        let text = if std::mem::take(&mut entry.separator) {
            format!("\n\n{delta}")
        } else {
            delta.to_string()
        };
        let append = !entry.streamed.is_empty();
        entry.streamed.push_str(&text);
        if let Some(open) = &mut entry.open {
            open.push_str(delta);
        }
        entry.publish(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: id.to_string(),
            context_id: entry.context.id.clone(),
            artifact: TaskEntry::artifact(id, text),
            append,
            last_chunk: false,
        }));
    }

    /// A finished assistant message: its text joins the final reply.
    pub fn assistant_message_end(&mut self, id: &str, text: &str) {
        if let Some(entry) = self.live(id) {
            entry.open = None;
            entry.push_reply(text);
        }
    }

    /// Publish one opt-in `trace-v1` event on the task's stream as a
    /// `TaskStatusUpdateEvent` carrying a structured `Part::data` message.
    /// Delivered only to subscribers that negotiated `trace-v1`.
    pub fn trace_update(&mut self, id: &str, kind: &str, payload: Value) {
        let Some(entry) = self.live(id) else {
            return;
        };
        if entry
            .trace_stream
            .as_ref()
            .is_none_or(|stream| stream.receiver_count() == 0)
        {
            return;
        }
        let mut metadata = BTreeMap::new();
        metadata.insert(TRACE_V1_EXTENSION_URI.to_string(), json!({ "kind": kind }));
        let message = Message {
            message_id: uuid::Uuid::new_v4().to_string(),
            context_id: Some(entry.context.id.clone()),
            task_id: Some(id.to_string()),
            role: Role::Agent,
            parts: vec![Part::data(payload)],
            metadata: Some(metadata),
        };
        let status = TaskStatus {
            state: entry.state,
            message: Some(message),
            timestamp: crate::util::iso_from_unix_ms(crate::util::now_ms()),
        };
        entry.publish_trace(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: id.to_string(),
            context_id: entry.context.id.clone(),
            status,
        }));
    }

    /// Accumulate one assistant message's token usage and cumulative cost for
    /// the settled `trace` artifact.
    pub fn record_usage(&mut self, id: &str, usage: AssistantUsage, cost_usd: Option<f64>) {
        let Some(entry) = self.live(id) else {
            return;
        };
        let slot = entry
            .trace_usage
            .get_or_insert_with(TaskTraceUsage::default);
        slot.input_tokens = slot.input_tokens.saturating_add(usage.input_tokens);
        slot.output_tokens = slot.output_tokens.saturating_add(usage.output_tokens);
        if let Some(cached_read) = usage.cached_read_tokens {
            slot.cached_read_tokens = Some(
                slot.cached_read_tokens
                    .unwrap_or(0)
                    .saturating_add(cached_read),
            );
        }
        if let Some(cached_write) = usage.cached_write_tokens {
            slot.cached_write_tokens = Some(
                slot.cached_write_tokens
                    .unwrap_or(0)
                    .saturating_add(cached_write),
            );
        }
        slot.total_tokens = slot.total_tokens.saturating_add(usage.total_tokens);
        if let Some(cost) = cost_usd {
            slot.cost_usd = Some(cost);
        }
    }

    /// Settle a live task: the complete artifact (replacing the live
    /// chunks), optional `trace-v1` artifact (usage), then the terminal
    /// status, which ends every stream. A FAILED task carries `error` as its
    /// status message. Returns the settled snapshot, or `None` when the task
    /// already settled.
    pub fn settle(&mut self, id: &str, state: TaskState, error: Option<String>) -> Option<Task> {
        let entry = self.live(id)?;
        if let Some(unfinished) = entry.open.take() {
            entry.push_reply(&unfinished);
        }
        if !entry.reply.is_empty() {
            entry.publish(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                task_id: id.to_string(),
                context_id: entry.context.id.clone(),
                artifact: TaskEntry::artifact(id, entry.reply.clone()),
                append: false,
                last_chunk: true,
            }));
        }
        if let Some(trace_artifact) =
            TaskEntry::build_trace_artifact(id, entry.trace_usage.as_ref())
        {
            entry.trace_artifact = Some(trace_artifact.clone());
            entry.publish_trace(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                task_id: id.to_string(),
                context_id: entry.context.id.clone(),
                artifact: trace_artifact,
                append: false,
                last_chunk: true,
            }));
        }
        entry.status_message = error.map(|error| Message {
            message_id: uuid::Uuid::new_v4().to_string(),
            context_id: Some(entry.context.id.clone()),
            task_id: Some(id.to_string()),
            role: Role::Agent,
            parts: vec![Part::text(error)],
            metadata: None,
        });
        entry.publish_status(id, state);
        entry.stream = None;
        entry.trace_stream = None;
        entry.streamed = String::new();
        let snapshot = entry.snapshot(id, None, true, false);
        self.terminal_order.push_back(id.to_string());
        while self.terminal_order.len() > RETAINED_TERMINAL_TASKS {
            if let Some(oldest) = self.terminal_order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        Some(snapshot)
    }

    pub fn snapshot(
        &self,
        id: &str,
        history_length: Option<u32>,
        include_trace: bool,
    ) -> Option<Task> {
        self.entries
            .get(id)
            .map(|entry| entry.snapshot(id, history_length, true, include_trace))
    }

    /// The task's current snapshot and a receiver for every later frame.
    pub fn subscribe(
        &self,
        id: &str,
        history_length: Option<u32>,
        include_trace: bool,
    ) -> Result<(Task, broadcast::Receiver<StreamResponse>), SubscribeError> {
        let entry = self.entries.get(id).ok_or(SubscribeError::NotFound)?;
        if entry.state.is_terminal() {
            return Err(SubscribeError::Terminal);
        }
        let sender = if include_trace {
            &entry.trace_stream
        } else {
            &entry.stream
        };
        Ok((
            entry.snapshot(id, history_length, true, include_trace),
            sender.as_ref().expect("a live task streams").subscribe(),
        ))
    }

    pub fn live_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| !entry.state.is_terminal())
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn live(&mut self, id: &str) -> Option<&mut TaskEntry> {
        self.entries
            .get_mut(id)
            .filter(|entry| !entry.state.is_terminal())
    }

    /// One `ListTasks` page of `client`'s tasks: newest update first (ties
    /// by id), resuming strictly after the page token's `updatedAt:id`
    /// boundary. `Err` names the invalid parameter.
    pub fn list(
        &self,
        client: &str,
        params: &ListTasksParams,
        include_trace: bool,
    ) -> Result<ListTasksResponse, &'static str> {
        let page_size = match params.page_size {
            None => DEFAULT_PAGE_SIZE,
            Some(size @ 1..=MAX_PAGE_SIZE) => size,
            Some(_) => return Err("pageSize"),
        };
        let after = match params.status_timestamp_after.as_deref() {
            None => None,
            Some(timestamp) => {
                Some(crate::util::iso_to_unix_ms(timestamp).ok_or("statusTimestampAfter")?)
            }
        };
        let boundary = match params
            .page_token
            .as_deref()
            .filter(|token| !token.is_empty())
        {
            None => None,
            Some(token) => {
                let (at, id) = token
                    .strip_prefix(self.run.as_str())
                    .and_then(|rest| rest.strip_prefix(':')?.split_once(':'))
                    .ok_or("pageToken")?;
                Some((at.parse::<u64>().map_err(|_| "pageToken")?, id))
            }
        };
        let context = params.context_id.as_deref().filter(|id| !id.is_empty());
        let mut rows: Vec<(&String, &TaskEntry)> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.context.client == client
                    && context.is_none_or(|context| entry.context.id == context)
                    && params.status.is_none_or(|state| entry.state == state)
                    && after.is_none_or(|after| entry.updated_at >= after)
            })
            .collect();
        rows.sort_by(|a, b| (b.1.updated_at, b.0).cmp(&(a.1.updated_at, a.0)));
        let total_size = rows.len() as u32;
        let start = boundary.map_or(0, |(at, id)| {
            rows.partition_point(|(row_id, entry)| (entry.updated_at, row_id.as_str()) >= (at, id))
        });
        let page: Vec<_> = rows.iter().skip(start).take(page_size as usize).collect();
        let next_page_token = match page.last() {
            Some((id, entry)) if start + page.len() < rows.len() => {
                format!("{}:{}:{id}", self.run, entry.updated_at)
            }
            _ => String::new(),
        };
        Ok(ListTasksResponse {
            tasks: page
                .iter()
                .map(|(id, entry)| {
                    entry.snapshot(
                        id,
                        params.history_length,
                        params.include_artifacts,
                        include_trace,
                    )
                })
                .collect(),
            next_page_token,
            page_size,
            total_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(context: &str) -> Message {
        Message {
            message_id: "m-1".into(),
            context_id: Some(context.into()),
            task_id: None,
            role: Role::User,
            parts: vec![Part::text("hi")],
            metadata: None,
        }
    }

    fn drain(rx: &mut broadcast::Receiver<StreamResponse>) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|frame| serde_json::to_value(frame).unwrap())
            .collect()
    }

    fn drain_all(rx: &mut broadcast::Receiver<StreamResponse>) -> Vec<StreamResponse> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn a_task_streams_chunks_then_its_final_artifact_and_terminal_status() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        let (first, mut rx) = tasks.subscribe("t", None, false).unwrap();
        assert_eq!(first.status.state, TaskState::Submitted);
        assert!(tasks.start("t"));
        tasks.assistant_message_start("t");
        tasks.text_delta("t", "Hel");
        tasks.text_delta("t", "lo");
        // A mid-stream subscriber's snapshot holds what the chunks built.
        let (mid, _) = tasks.subscribe("t", None, false).unwrap();
        assert_eq!(
            mid.artifacts.unwrap()[0].parts[0].text.as_deref(),
            Some("Hello")
        );
        tasks.assistant_message_end("t", "Hello");
        tasks.assistant_message_start("t");
        tasks.text_delta("t", "Done");
        tasks.assistant_message_end("t", "Done");
        let settled = tasks.settle("t", TaskState::Completed, None).unwrap();
        let frames = drain(&mut rx);
        let chunks: Vec<_> = frames
            .iter()
            .filter_map(|frame| frame.get("artifactUpdate"))
            .map(|update| {
                (
                    update["artifact"]["parts"][0]["text"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                    update["append"].as_bool().unwrap(),
                    update["lastChunk"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            chunks,
            [
                ("Hel".to_string(), false, false),
                ("lo".to_string(), true, false),
                ("\n\nDone".to_string(), true, false),
                ("Hello\n\nDone".to_string(), false, true),
            ]
        );
        assert_eq!(
            frames[0]["statusUpdate"]["status"]["state"],
            "TASK_STATE_WORKING"
        );
        assert_eq!(
            frames.last().unwrap()["statusUpdate"]["status"]["state"],
            "TASK_STATE_COMPLETED"
        );
        assert_eq!(settled.history.len(), 2);
        assert_eq!(
            settled.artifacts.unwrap()[0].parts[0].text.as_deref(),
            Some("Hello\n\nDone")
        );
        // The first verdict stands; late frames change nothing.
        assert!(tasks.settle("t", TaskState::Canceled, None).is_none());
        tasks.text_delta("t", "late");
        assert!(drain(&mut rx).is_empty());
        assert_eq!(
            tasks.subscribe("t", None, false).unwrap_err(),
            SubscribeError::Terminal
        );
    }

    #[test]
    fn a_failed_task_carries_its_own_status_message_and_history_trims() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        tasks.start("t");
        tasks.assistant_message_end("t", "partial");
        let failed = tasks
            .settle("t", TaskState::Failed, Some("model error".into()))
            .unwrap();
        let status = failed.status.message.unwrap();
        assert_eq!(status.parts[0].text.as_deref(), Some("model error"));
        assert_ne!(status.message_id, failed.history[1].message_id);
        assert_eq!(
            tasks.snapshot("t", Some(1), false).unwrap().history.len(),
            1
        );
        assert!(tasks
            .snapshot("t", Some(0), false)
            .unwrap()
            .history
            .is_empty());
    }

    #[test]
    fn an_unfinished_message_stays_in_the_reply() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        tasks.start("t");
        assert_eq!(
            tasks.snapshot("t", None, false).unwrap().artifacts,
            Some(Vec::new())
        );
        tasks.assistant_message_start("t");
        tasks.text_delta("t", "half an ans");
        // A failure emits its own (empty) message instead of finishing it.
        tasks.assistant_message_start("t");
        tasks.assistant_message_end("t", "");
        let failed = tasks
            .settle("t", TaskState::Failed, Some("boom".into()))
            .unwrap();
        assert_eq!(
            failed.artifacts.unwrap()[0].parts[0].text.as_deref(),
            Some("half an ans")
        );
    }

    #[test]
    fn a_canceled_submitted_task_never_starts() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        let mut watch = tasks.status_watch("t").unwrap();
        tasks.settle("t", TaskState::Canceled, None).unwrap();
        assert!(watch.borrow_and_update().0.is_terminal());
        assert!(!tasks.start("t"));
    }

    #[test]
    fn input_required_transitions_publish_question_and_resume_working() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        let (_, mut rx) = tasks.subscribe("t", None, false).unwrap();
        let mut watch = tasks.status_watch("t").unwrap();
        assert!(tasks.start("t"));
        let options = vec!["Alpha".to_string(), "Beta".to_string()];
        assert!(tasks.require_input("t", "choice-1", "Pick one?", &options));
        let (state, seq) = *watch.borrow_and_update();
        assert_eq!(state, TaskState::InputRequired);
        assert_eq!(seq, 2);
        let snap = tasks.snapshot("t", None, false).unwrap();
        let prompt = snap.status.message.unwrap();
        assert_eq!(prompt.role, Role::Agent);
        assert_eq!(prompt.parts.len(), 2);
        assert_eq!(prompt.parts[0].text.as_deref(), Some("Pick one?"));
        assert_eq!(
            prompt.parts[1].data,
            Some(serde_json::json!({
                "choiceId": "choice-1",
                "question": "Pick one?",
                "options": ["Alpha", "Beta"],
            }))
        );
        assert!(tasks.resume_working("t"));
        let (state, seq) = *watch.borrow_and_update();
        assert_eq!(state, TaskState::Working);
        assert_eq!(seq, 3);
        assert!(tasks
            .snapshot("t", None, false)
            .unwrap()
            .status
            .message
            .is_none());
        tasks.assistant_message_end("t", "picked Alpha");
        tasks.settle("t", TaskState::Completed, None).unwrap();
        let states: Vec<_> = drain(&mut rx)
            .into_iter()
            .filter_map(|frame| {
                frame
                    .get("statusUpdate")
                    .and_then(|u| u["status"]["state"].as_str())
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(
            states,
            vec![
                "TASK_STATE_WORKING",
                "TASK_STATE_INPUT_REQUIRED",
                "TASK_STATE_WORKING",
                "TASK_STATE_COMPLETED",
            ]
        );
    }

    #[test]
    fn list_pages_newest_first_and_filters() {
        let mut tasks = Tasks::default();
        for (index, context) in ["a", "b", "a"].iter().enumerate() {
            let id = format!("t{index}");
            tasks.admit(&id, "client", message(context));
            tasks.entries.get_mut(&id).unwrap().updated_at = index as u64;
        }
        let page = |token: Option<String>| {
            tasks
                .list(
                    "client",
                    &ListTasksParams {
                        page_size: Some(2),
                        page_token: token,
                        ..Default::default()
                    },
                    false,
                )
                .unwrap()
        };
        let first = page(None);
        let ids: Vec<_> = first.tasks.iter().map(|task| task.id.as_str()).collect();
        assert_eq!((ids, first.total_size), (vec!["t2", "t1"], 3));
        let second = page(Some(first.next_page_token));
        assert_eq!(second.tasks[0].id, "t0");
        assert_eq!(second.next_page_token, "");
        let filtered = tasks
            .list(
                "client",
                &ListTasksParams {
                    context_id: Some("a".into()),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(filtered.total_size, 2);
        assert!(filtered.tasks.iter().all(|task| task.artifacts.is_none()));
        for bad in [
            ListTasksParams {
                page_size: Some(0),
                ..Default::default()
            },
            ListTasksParams {
                page_token: Some("x".into()),
                ..Default::default()
            },
            // A token minted by an earlier server run.
            ListTasksParams {
                page_token: Some("0badc0de:1:t1".into()),
                ..Default::default()
            },
            ListTasksParams {
                status_timestamp_after: Some("yesterday".into()),
                ..Default::default()
            },
        ] {
            assert!(tasks.list("client", &bad, false).is_err());
        }
    }

    #[test]
    fn trace_updates_and_settled_trace_artifact_stay_scoped_to_trace_v1() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        let (_, mut default_rx) = tasks.subscribe("t", None, false).unwrap();
        let (_, mut trace_rx) = tasks.subscribe("t", None, true).unwrap();
        assert!(tasks.start("t"));
        tasks.trace_update(
            "t",
            "thinking_delta",
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "plan" } }),
        );
        tasks.assistant_message_start("t");
        tasks.text_delta("t", "answer");
        tasks.assistant_message_end("t", "answer");
        tasks.record_usage(
            "t",
            AssistantUsage {
                input_tokens: 100,
                output_tokens: 25,
                cached_read_tokens: Some(40),
                cached_write_tokens: None,
                total_tokens: 165,
            },
            Some(0.0042),
        );
        tasks.settle("t", TaskState::Completed, None);

        let default_frames = drain_all(&mut default_rx);
        assert!(
            default_frames.iter().all(|frame| match frame {
                StreamResponse::StatusUpdate(update) => update
                    .status
                    .message
                    .as_ref()
                    .and_then(|msg| msg.metadata.as_ref())
                    .and_then(|meta| meta.get(TRACE_V1_EXTENSION_URI))
                    .is_none(),
                StreamResponse::ArtifactUpdate(update) => update.artifact.name != "trace",
            }),
            "default stream must receive no trace frames or trace artifacts"
        );

        let trace_frames = drain_all(&mut trace_rx);
        let trace_events: Vec<&StreamResponse> = trace_frames
            .iter()
            .filter(|frame| match frame {
                StreamResponse::StatusUpdate(update) => update
                    .status
                    .message
                    .as_ref()
                    .and_then(|msg| msg.metadata.as_ref())
                    .and_then(|meta| meta.get(TRACE_V1_EXTENSION_URI))
                    .is_some(),
                StreamResponse::ArtifactUpdate(update) => update.artifact.name == "trace",
            })
            .collect();
        assert_eq!(
            trace_events.len(),
            2,
            "live trace status + settled trace artifact"
        );
        assert!(matches!(trace_events[0], StreamResponse::StatusUpdate(_)));
        assert!(matches!(trace_events[1], StreamResponse::ArtifactUpdate(_)));

        let default_snap = tasks.snapshot("t", None, false).unwrap();
        let default_artifacts = default_snap.artifacts.unwrap();
        assert_eq!(default_artifacts.len(), 1);
        assert_eq!(default_artifacts[0].name, "response");

        let trace_snap = tasks.snapshot("t", None, true).unwrap();
        let trace_artifacts = trace_snap.artifacts.unwrap();
        assert_eq!(trace_artifacts.len(), 2);
        assert_eq!(trace_artifacts[1].name, "trace");
        let trace_data = trace_artifacts[1].parts[0].data.as_ref().unwrap();
        assert_eq!(trace_data["usage"]["inputTokens"], 100);
        assert_eq!(trace_data["usage"]["outputTokens"], 25);
        assert_eq!(trace_data["usage"]["cachedReadTokens"], 40);
        assert_eq!(trace_data["usage"]["totalTokens"], 165);
    }

    #[test]
    fn trace_burst_does_not_lag_default_stream_subscribers() {
        let mut tasks = Tasks::default();
        tasks.admit("t", "client", message("c"));
        let (_, mut default_rx) = tasks.subscribe("t", None, false).unwrap();
        let (_, mut trace_rx) = tasks.subscribe("t", None, true).unwrap();
        assert!(tasks.start("t"));
        for idx in 0..(STREAM_CAPACITY + 64) {
            tasks.trace_update(
                "t",
                "thinking_delta",
                json!({ "sessionUpdate": "agent_thought_chunk", "idx": idx }),
            );
        }
        tasks.assistant_message_start("t");
        tasks.text_delta("t", "ok");
        tasks.assistant_message_end("t", "ok");
        tasks.settle("t", TaskState::Completed, None).unwrap();

        // Confirm the burst genuinely overflowed the trace broadcast ring buffer.
        assert!(matches!(
            trace_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));

        // The default non-extension subscriber must drain every core frame with zero lag.
        let mut core_frames = Vec::new();
        loop {
            match default_rx.try_recv() {
                Ok(frame) => core_frames.push(frame),
                Err(broadcast::error::TryRecvError::Closed) => break,
                Err(other) => panic!("unexpected default stream error: {other:?}"),
            }
        }
        assert_eq!(core_frames.len(), 4);
        assert!(matches!(
            &core_frames[0],
            StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Working
        ));
        assert!(matches!(
            &core_frames[1],
            StreamResponse::ArtifactUpdate(u) if !u.last_chunk && u.artifact.parts[0].text.as_deref() == Some("ok")
        ));
        assert!(matches!(
            &core_frames[2],
            StreamResponse::ArtifactUpdate(u) if u.last_chunk && u.artifact.parts[0].text.as_deref() == Some("ok")
        ));
        assert!(matches!(
            &core_frames[3],
            StreamResponse::StatusUpdate(u) if u.status.state == TaskState::Completed
        ));
    }
}
