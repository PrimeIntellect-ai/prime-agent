//! The `ipython` tool: persistent Python REPL execution through a kernel —
//! the model-facing definition, result text composition, busy-kernel choice,
//! and the rlm bootstrap code. Kernel process management lives behind the
//! [`IpythonKernelProvisioner`] trait, owned by the kernel manager module.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::json;

use crate::settings::types::DEFAULT_PYTHON_CELL_TIMEOUT_MS;

use crate::tools::busy_wait::{self, SpinAction};

mod diff;
use crate::tools::tool_definition::{
    AbortSignal, ExecutionMode, OnUpdate, ToolContentBlock, ToolDefinition, ToolExecutionResult,
    ToolUpdate,
};
use diff::generate_diff_string;

/// Mime types the model context accepts as images.
pub const IMAGE_MIME_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Mime types the model context accepts as videos (the attach-video skill's formats).
pub const VIDEO_MIME_TYPES: [&str; 2] = ["video/mp4", "video/webm"];

// Kernel execution types

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelErrorInfo {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// A media attachment loaded into context (e.g. by the attach-image skill).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    pub data: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

#[derive(Debug, Clone, Default)]
pub struct ExecuteResult {
    pub status: ExecuteStatus,
    pub stdout: String,
    pub stderr: String,
    pub result: Option<String>,
    pub duration_ms: Option<u64>,
    /// Output that arrived without this cell's id, shown separately.
    pub background_output: Option<String>,
    pub error: Option<KernelErrorInfo>,
    pub attachments: Vec<KernelAttachment>,
    /// File edits displayed by this cell, in order.
    pub diffs: Vec<crate::kernel::shared::KernelDiffDisplay>,
    /// Agent messages sent from this cell, in order (TS
    /// `sentAgentMessages` on the tool-result details).
    pub sent_agent_messages: Vec<crate::kernel::shared::KernelSentAgentMessage>,
    /// The `bash()` commands this cell started, summarized for display
    /// (`bashCommands` on the tool-result details).
    pub bash_commands: Option<crate::kernel::shared::KernelBashCommands>,
    /// The cell's `rlm.session.messages` reads (`transcriptReads` on the
    /// tool-result details).
    pub transcript_reads: Vec<serde_json::Value>,
    /// `Some` when this call did not wait for the cell: the wait returned
    /// early (a user/inbox interrupt, or the wait budget) and the cell keeps
    /// running; its completion arrives as a notice.
    pub detached: Option<crate::kernel::shared::DetachedCell>,
    /// The messages the cell's `rlm.inbox.read` calls returned
    /// (`inboxMessages` on the tool-result details).
    pub inbox_messages: Vec<serde_json::Value>,
    /// The cell ended the turn via the sanctioned `rlm.end_turn()` call:
    /// the host marked the execution, and this result terminates the tool
    /// batch (the "turn ended" note on the tool-result text).
    pub ended_turn: bool,
}

/// The wire form of one sent agent message (TS `KernelSentAgentMessage`):
/// `id`, `message`, `deliveryStatus`, `receiverRole` when present, and the
/// `target` endpoint (`sessionName` only when present).
#[must_use]
pub fn sent_agent_message_json(
    sent: &crate::kernel::shared::KernelSentAgentMessage,
) -> serde_json::Value {
    use crate::kernel::shared::{SentAgentMessageTarget, SentDeliveryStatus};
    let crate::kernel::shared::KernelSentAgentMessage {
        id,
        message,
        delivery_status,
        receiver_role,
        target:
            SentAgentMessageTarget {
                active_session_id,
                session_id,
                session_name,
            },
    } = sent;
    let delivery = match delivery_status {
        SentDeliveryStatus::Delivered => "delivered",
        SentDeliveryStatus::Queued => "queued",
    };
    let mut value = json!({
        "id": id,
        "message": message,
        "deliveryStatus": delivery,
        "target": {
            "activeSessionId": active_session_id,
            "sessionId": session_id,
        },
    });
    if let Some(role) = receiver_role {
        value["receiverRole"] = json!(role.as_str());
    }
    if let Some(name) = session_name {
        value["target"]["sessionName"] = json!(name);
    }
    value
}

pub type StreamHandler = Arc<dyn Fn(&str, &'static str) + Send + Sync>;
pub type StreamFn = Option<StreamHandler>;

pub type LateSentAgentMessageHandler =
    std::sync::Arc<dyn Fn(&str, crate::kernel::shared::KernelSentAgentMessage) + Send + Sync>;

pub struct KernelExecuteOptions {
    pub signal: Option<AbortSignal>,
    /// The model's per-call `timeout`, clamped to the allowed range; `None`
    /// keeps the session's default limit.
    pub timeout_ms: Option<u64>,
    /// Streams cell output while the cell runs.
    pub on_stream: StreamFn,
    pub on_late_sent_agent_message: Option<crate::kernel::shared::LateSentAgentMessageCallback>,
}

type ExecuteCellFuture = Pin<Box<dyn Future<Output = anyhow::Result<ExecuteResult>> + Send>>;

/// A running kernel able to execute code cells.
pub trait KernelExecutor: Send + Sync {
    /// Execute one cell in the persistent kernel.
    fn execute(&self, code: &str, options: KernelExecuteOptions) -> ExecuteCellFuture;
}

/// Startup progress handler (TS: `KernelBootstrapProgressHandler`).
pub type BootstrapProgressHandler = Arc<dyn Fn(&str) + Send + Sync>;

type EnsureFuture = Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>>;

/// Owns the lazy create+start+bootstrap of one session's Python kernel.
/// Implementations memoize one running kernel (concurrent `ensure` calls await
/// the same in-flight startup; a failed startup clears the memo), and `kill`
/// terminates the kernel losing all in-memory state. Object-safe on purpose.
pub trait IpythonKernelProvisioner: Send + Sync {
    /// Start (or reuse) the kernel; resolves once it is ready to execute.
    fn ensure(
        &self,
        on_progress: Option<BootstrapProgressHandler>,
        signal: Option<AbortSignal>,
    ) -> EnsureFuture;

    /// Kill the kernel immediately, losing all in-memory state.
    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    /// Stop the backgrounded cell `cell_id` and resolve once it settled or
    /// its kernel was retired for ignoring the interrupt.
    fn stop_cell(&self, cell_id: &str) -> Pin<Box<dyn Future<Output = CellStop> + Send>>;
    /// Whether the kernel this provisioner serves restarted because a
    /// forced stop retired its predecessor (a cell that ignored its stop
    /// interrupt); reading takes the note, so exactly one foreground
    /// result reports the restart.
    fn take_kernel_restart_note(&self) -> bool {
        false
    }

    fn has_background_work(&self) -> bool {
        false
    }
}

/// The outcome of a `stop_cell` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellStop {
    /// No backgrounded cell with that id is running.
    NotRunning,
    /// The cell stopped on its interrupt.
    Stopped,
    /// The cell ignored its interrupt, so its kernel was retired.
    KernelRetired,
}

pub fn kernel_restart_notice() -> &'static str {
    "<ipython_kernel_reset>\nThe Python kernel was restarted after a previous interrupted cell kept running. Variables, imports, async tasks, and open resources from before the restart are no longer available; recreate them before using them.\n</ipython_kernel_reset>"
}

// Tool definition

/// Turn supported kernel media attachments into content blocks (images then
/// videos), shared by both the foreground tool result and the background
/// completion notice so the two lanes stay in lockstep.
#[must_use]
pub fn media_blocks_from_attachments(attachments: &[KernelAttachment]) -> Vec<ToolContentBlock> {
    let mut blocks = image_blocks_from_attachments(attachments);
    blocks.extend(video_blocks_from_attachments(attachments));
    blocks
}

/// Turn kernel image attachments into tool content blocks; non-images are dropped.
/// When any image carries a non-empty source path, precedes each image with a 1-based
/// `[Image N: <path>]` (or `[Image N]` for anonymous images) text label so flattened
/// providers preserve exact image-to-path alignment.
pub fn image_blocks_from_attachments(attachments: &[KernelAttachment]) -> Vec<ToolContentBlock> {
    let images: Vec<&KernelAttachment> = attachments
        .iter()
        .filter(|a| IMAGE_MIME_TYPES.contains(&a.mime_type.as_str()))
        .collect();
    let label_images = images.iter().any(|attachment| {
        attachment
            .path
            .as_deref()
            .map(str::trim)
            .is_some_and(|path| !path.is_empty())
    });
    let mut blocks = Vec::new();
    for (idx, attachment) in images.into_iter().enumerate() {
        if label_images {
            let ordinal = idx + 1;
            let label = match attachment
                .path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
            {
                Some(path) => format!("[Image {ordinal}: {path}]"),
                None => format!("[Image {ordinal}]"),
            };
            blocks.push(ToolContentBlock::text(label));
        }
        blocks.push(ToolContentBlock::Image {
            data: attachment.data.clone(),
            mime_type: attachment.mime_type.clone(),
        });
    }
    blocks
}

/// Turn kernel video attachments into video blocks; non-videos are dropped.
pub fn video_blocks_from_attachments(attachments: &[KernelAttachment]) -> Vec<ToolContentBlock> {
    attachments
        .iter()
        .filter(|a| VIDEO_MIME_TYPES.contains(&a.mime_type.as_str()))
        .map(|a| ToolContentBlock::Video {
            data: a.data.clone(),
            mime_type: a.mime_type.clone(),
        })
        .collect()
}

fn format_execute_text(result: &ExecuteResult, background_output: Option<&str>) -> String {
    if let Some(detached) = &result.detached {
        // The detach note rides the foreground result; the settled output
        // under it is the cell's partial text.
        let mut text = settled_cell_output_text(result, background_output);
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(&background_cell_message(detached));
        return text;
    }
    settled_cell_output_text(result, background_output)
}

/// The settled-output text of one cell: stdout, stderr, the result value,
/// a failed cell's failure, and the bounded unattributed background
/// output. The composition the foreground tool result and the background
/// completion notice share (the foreground appends its own detach and
/// kernel-restart notes on top). A failure renders its traceback, or its
/// error name and value when the traceback is empty — a host-generated
/// stop (an ignored cancel retiring the kernel) has no traceback, so its
/// cause must reach the model text, never only the structured details.
#[must_use]
pub fn settled_cell_output_text(result: &ExecuteResult, background_output: Option<&str>) -> String {
    let mut text = result.stdout.clone();
    let mut push = |part: &str| {
        if !part.is_empty() {
            text.push_str(if text.is_empty() { "" } else { "\n" });
            text.push_str(part);
        }
    };
    push(&result.stderr);
    if let Some(result_text) = &result.result {
        push(result_text);
    }
    if let Some(error) = &result.error {
        if error.traceback.is_empty() {
            push(&format!("{}: {}", error.ename, error.evalue));
        } else {
            push(&error.traceback.join("\n"));
        }
    }
    if let Some(background) = background_output {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(
            text,
            "{separator}[background output (unattributed)]\n{background}"
        );
    }
    text
}

/// Merge one settled cell's structured details into `details`: the
/// bash-command summary, transcript reads, the error fields, rendered
/// diffs, and sent-agent-message receipts. The composition the foreground
/// tool result and the background completion notice share; the callers add
/// their own identity keys (status, ids, restarts) around it.
pub fn settled_cell_details(details: &mut serde_json::Value, result: &ExecuteResult) {
    if let Some(bash) = &result.bash_commands {
        details["bashCommands"] = json!({
            "first": bash.first,
            "count": bash.count,
            "lines": bash.lines,
        });
    }
    if !result.transcript_reads.is_empty() {
        details["transcriptReads"] = json!(result.transcript_reads);
    }
    if let Some(error) = &result.error {
        details["error"] = json!({
            "ename": error.ename,
            "evalue": error.evalue,
            "traceback": error.traceback,
        });
        details["errorEname"] = json!(error.ename);
    }
    if !result.diffs.is_empty() {
        details["diffs"] = json!(result
            .diffs
            .iter()
            .map(|diff| {
                let start_line = diff
                    .start_line
                    .and_then(|line| usize::try_from(line).ok())
                    .unwrap_or(1);
                json!({
                    "path": diff.path,
                    "diff": generate_diff_string(&diff.old_str, &diff.new_str, 4, start_line),
                })
            })
            .collect::<Vec<_>>());
    }
    if !result.attachments.is_empty() {
        details["attachments"] = json!(result
            .attachments
            .iter()
            .map(|attachment| {
                let mut row = serde_json::Map::new();
                row.insert("mimeType".to_string(), json!(attachment.mime_type));
                if let Some(path) = &attachment.path {
                    row.insert("path".to_string(), json!(path));
                }
                row.insert(
                    "bytes".to_string(),
                    json!(base64_byte_length(&attachment.data)),
                );
                serde_json::Value::Object(row)
            })
            .collect::<Vec<_>>());
    }
    if !result.sent_agent_messages.is_empty() {
        details["sentAgentMessages"] = json!(result
            .sent_agent_messages
            .iter()
            .map(sent_agent_message_json)
            .collect::<Vec<_>>());
    }
}

/// Decoded byte length of a base64 payload, without materializing it.
fn base64_byte_length(data: &str) -> u64 {
    let padding = if data.ends_with("==") {
        2
    } else {
        u64::from(data.ends_with('='))
    };
    (data.len() as u64 * 3 / 4).saturating_sub(padding)
}

/// Append `chunk` to `buffer` while keeping at most the trailing `max_chars`
/// Unicode scalar values so live tool-update snapshots stay bounded.
fn append_stream_tail(buffer: &mut String, chunk: &str, max_chars: usize) {
    if max_chars == 0 {
        buffer.clear();
        return;
    }
    buffer.push_str(chunk);
    let total_chars = buffer.chars().count();
    if total_chars > max_chars {
        let drop_chars = total_chars - max_chars;
        if let Some((byte_idx, _)) = buffer.char_indices().nth(drop_chars) {
            buffer.drain(..byte_idx);
        }
    }
}

/// Build an `on_stream` callback that accumulates output chunks into a
/// tail-capped buffer and emits each cumulative snapshot via `on_update`.
fn cumulative_stream_handler(on_update: OnUpdate, max_chars: usize) -> StreamHandler {
    let accumulated = std::sync::Mutex::new(String::new());
    Arc::new(move |chunk: &str, _stream: &'static str| {
        let snapshot = {
            let mut buffer = accumulated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            append_stream_tail(&mut buffer, chunk, max_chars);
            buffer.clone()
        };
        on_update(ToolUpdate {
            content: vec![ToolContentBlock::text(snapshot)],
            details: Some(json!({ "status": "ok" })),
        });
    })
}

/// The model-facing note for a call that returned early while its cell keeps
/// running (the auto-background): names the cause, the cell, and the
/// completion contract — a new cell can run while it waits at an await
/// point, the completion arrives as a notice, and backgrounded work is
/// stoppable.
fn background_cell_message(detached: &crate::kernel::shared::DetachedCell) -> String {
    use crate::kernel::shared::DetachReason;
    let cause = match detached.reason {
        DetachReason::Interrupted => "A new message interrupted the wait".to_string(),
        DetachReason::WaitBudget(ms) => {
            format!(
                "The cell outlived this call's {} wait budget",
                humanize_ms(ms)
            )
        }
    };
    format!(
        "{cause}; the cell was auto-backgrounded (cell {}) and keeps running — nothing was killed. \
Answer the incoming message or continue the turn: a new cell can run while it waits at an await \
point, but not while it runs synchronous code. Read the cell's results only after its completion notice arrives (the inbox carries it, or a full \
session row when it carries rich output). The user can cancel \
backgrounded work; a cell that ignores the cancel's interrupt has its kernel retired, which may \
lose unsnapshotted state.",
        detached.cell_id
    )
}

/// Milliseconds as one plain reading: whole seconds when the value divides,
/// a decimal otherwise, raw milliseconds under one second.
fn humanize_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{}.{:03}s", ms / 1000, ms % 1000)
    }
}

async fn execute_cell(
    provisioner: &dyn IpythonKernelProvisioner,
    report_startup_progress: BootstrapProgressHandler,
    code: &str,
    execute: KernelExecuteOptions,
) -> anyhow::Result<(ExecuteResult, bool)> {
    let manager = provisioner
        .ensure(Some(report_startup_progress), execute.signal.clone())
        .await?;
    let result = manager.execute(code, execute).await?;
    // A forced-stop retirement (an ignored cancel interrupt) revived a fresh
    // kernel under this call: the note rides this foreground result, once.
    Ok((result, provisioner.take_kernel_restart_note()))
}

pub struct IpythonToolOptions {
    /// Shared provisioner owning the kernel lifecycle.
    pub provisioner: Arc<dyn IpythonKernelProvisioner>,
    pub on_late_sent_agent_message: Option<LateSentAgentMessageHandler>,
    pub spin_detector: Option<busy_wait::BusyWaitSpinDetectorHandle>,
}

pub fn ipython_tool_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {
                "type": "string",
                "description": "Python code to execute in the persistent Python REPL. Use the target project's own environment for project imports, tests, scripts, CLIs, and dependency checks instead of direct kernel imports."
            },
            "timeout": {
                "type": "integer",
                "description": format!(
                    "Seconds this call waits before auto-backgrounding a still-running cell (default {} unless the user configured otherwise, max {PYTHON_REPL_TIMEOUT_MAX_S}). The cell keeps running and its completion notice arrives in the inbox, or as a full session row when it carries rich output.",
                    DEFAULT_PYTHON_CELL_TIMEOUT_MS / 1000
                )
            },
            "stop_cell": {
                "type": "string",
                "description": "Id of a backgrounded cell to stop before this code runs, as named in a KernelBusy refusal or in the cell's auto-background notice. The cell is interrupted; if it ignores the interrupt, the kernel restarts and unsnapshotted state is lost."
            }
        }
    })
}

/// The largest per-call `timeout` the model may pass, in seconds.
pub const PYTHON_REPL_TIMEOUT_MAX_S: u64 = 180;

/// The model's `timeout` argument as a cell limit in milliseconds, clamped to
/// 1..=[`PYTHON_REPL_TIMEOUT_MAX_S`] seconds.
fn timeout_arg_ms(params: &serde_json::Value) -> Option<u64> {
    let seconds = params.get("timeout")?.as_f64()?;
    Some((seconds as u64).clamp(1, PYTHON_REPL_TIMEOUT_MAX_S) * 1000)
}

#[must_use]
pub fn ipython_tool_description() -> &'static str {
    "Execute Python code in a persistent Python REPL. Top-level `await` is supported. Variables, imports, and loaded data persist across calls, and are revived on a best-effort basis when a session is resumed (objects that cannot be serialized are dropped and reported). Long-running cells, awaiting a handle, and waits (`await asyncio.sleep(...)` or `time.sleep(...)`) keep the turn open; prefer `await asyncio.sleep(...)` over blocking `time.sleep(...)` and prefer awaiting handles or completion notices for background work. Run shell commands with `bash('cmd')` / `await bash('cmd')`. Project imports, tests, scripts, CLIs, and dependency checks should run through the target project's own environment."
}

#[tracing::instrument(
    level = "debug",
    name = "tool_ipython_execute",
    skip(options, on_update, on_late_sent_agent_message)
    fields(code),
)]
pub async fn execute_ipython(
    options: &IpythonToolOptions,
    code: &str,
    timeout_ms: Option<u64>,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
    on_late_sent_agent_message: Option<crate::kernel::shared::LateSentAgentMessageCallback>,
) -> anyhow::Result<ToolExecutionResult> {
    let report_startup_progress: BootstrapProgressHandler = {
        let on_update = on_update.clone();
        Arc::new(move |message: &str| {
            if let Some(on_update) = &on_update {
                on_update(ToolUpdate {
                    content: vec![ToolContentBlock::text(message.to_string())],
                    details: Some(json!({ "status": "starting" })),
                });
            }
        })
    };

    // Stream cumulative cell output snapshots as in-flight updates so
    // replacing consumers (ACP tool_call_update and TUI tool cards) show the
    // full output so far rather than only the latest chunk.
    let stream_update: StreamFn = on_update.clone().map(|on_update| {
        cumulative_stream_handler(on_update, crate::kernel::shared::DEFAULT_MAX_OUTPUT_CHARS)
    });

    let result = execute_cell(
        options.provisioner.as_ref(),
        report_startup_progress,
        code,
        KernelExecuteOptions {
            signal,
            timeout_ms,
            on_stream: stream_update,
            on_late_sent_agent_message,
        },
    )
    .await;

    // The full context chain, not just the outermost layer: a bare top-level
    // message hides the actual cause of kernel failures.
    let (r, kernel_restarted) = result.map_err(|err| anyhow::anyhow!("{err:#}"))?;

    let mut text = format_execute_text(&r, r.background_output.as_deref());
    if kernel_restarted {
        text = if text.is_empty() {
            kernel_restart_notice().to_string()
        } else {
            format!("{}\n\n{}", kernel_restart_notice(), text)
        };
    }
    // The sanctioned turn-end confirmation: short, and it lands in the
    // transcript for replay of the ended turn.
    let spin_action = observe_spin(options, code);
    if r.ended_turn {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(text, "{separator}turn ended");
    }
    let spin_note = match spin_action {
        SpinAction::None => "",
        SpinAction::Warn => busy_wait::SPIN_WARNING_MESSAGE,
        SpinAction::EndTurn => busy_wait::SPIN_END_TURN_MESSAGE,
    };
    if !spin_note.is_empty() {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(text, "{separator}{spin_note}");
    }

    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(media_blocks_from_attachments(&r.attachments));

    let status = match r.status {
        ExecuteStatus::Ok => "ok",
        ExecuteStatus::Aborted => "aborted",
        ExecuteStatus::Error => "error",
    };
    let mut details = json!({
        "status": status,
        "kernelRestarted": kernel_restarted,
    });
    if let Some(duration) = r.duration_ms {
        details["durationMs"] = json!(duration);
    }
    if !r.stdout.is_empty() {
        details["stdout"] = json!(r.stdout);
    }
    if !r.stderr.is_empty() {
        details["stderr"] = json!(r.stderr);
    }
    if let Some(result_text) = &r.result {
        details["result"] = json!(result_text);
    }
    if !r.inbox_messages.is_empty() {
        details["inboxMessages"] = json!(r.inbox_messages);
    }
    if let Some(background) = &r.background_output {
        details["backgroundOutput"] = json!(background);
    }
    settled_cell_details(&mut details, &r);

    // The flagged cell ends the turn: the batch rule terminates the run's
    // turn once every call in the message has executed.
    Ok(ToolExecutionResult {
        content,
        details: Some(details),
        is_error: r.status == ExecuteStatus::Error || r.status == ExecuteStatus::Aborted,
        terminate: (r.ended_turn || spin_action == SpinAction::EndTurn).then_some(true),
    })
}

fn observe_spin(options: &IpythonToolOptions, code: &str) -> busy_wait::SpinAction {
    let Some(detector) = options.spin_detector.as_ref() else {
        return SpinAction::None;
    };
    let has_bg_work = options.provisioner.has_background_work();
    let mut detector = detector
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    detector.observe(code, has_bg_work)
}

/// The `python_repl` tool definition: exact name, schema, and description.
#[must_use]
pub fn create_ipython_tool_definition(_cwd: &str, options: IpythonToolOptions) -> ToolDefinition {
    let options = Arc::new(options);
    let execute: crate::tools::tool_definition::ExecuteFn = {
        let options = options;
        Arc::new(move |tool_call_id, params, signal, on_update| {
            let options = options.clone();
            let on_late_sent_agent_message =
                options.on_late_sent_agent_message.as_ref().map(|handler| {
                    let handler = std::sync::Arc::clone(handler);
                    let tool_call_id = tool_call_id.to_string();
                    std::sync::Arc::new(move |message| handler(&tool_call_id, message))
                        as crate::kernel::shared::LateSentAgentMessageCallback
                });
            Box::pin(async move {
                let code = params
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("python_repl tool requires a code string"))?
                    .to_string();
                let stop_cell_id = match params.get("stop_cell") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(cell_id)) => {
                        (!cell_id.trim().is_empty()).then_some(cell_id.as_str())
                    }
                    Some(_) => anyhow::bail!("python_repl stop_cell must be a string"),
                };
                let stop_note = match stop_cell_id {
                    None => None,
                    Some(cell_id) => Some(match options.provisioner.stop_cell(cell_id).await {
                        CellStop::NotRunning => anyhow::bail!(
                            "No running backgrounded cell '{cell_id}', so this cell did not run."
                        ),
                        CellStop::Stopped => format!("Stopped cell '{cell_id}'."),
                        CellStop::KernelRetired => format!(
                            "Cell '{cell_id}' ignored the interrupt; the kernel restarted and unsnapshotted state was lost."
                        ),
                    }),
                };
                let result = execute_ipython(
                    &options,
                    &code,
                    timeout_arg_ms(&params),
                    signal,
                    on_update,
                    on_late_sent_agent_message,
                )
                .await;
                let Some(note) = stop_note else {
                    return result;
                };
                let mut result = result.map_err(|err| anyhow::anyhow!("{note}\n{err:#}"))?;
                if let Some(ToolContentBlock::Text { text }) = result.content.first_mut() {
                    *text = if text.is_empty() {
                        note
                    } else {
                        format!("{note}\n{text}")
                    };
                }
                Ok(result)
            })
        })
    };
    ToolDefinition {
        name: pa_types::ai::PYTHON_TOOL_NAME.to_string(),
        label: pa_types::ai::PYTHON_TOOL_NAME.to_string(),
        description: ipython_tool_description().to_string(),
        prompt_snippet:
            "python_repl - persistent Python REPL for code, state, and bash() orchestration"
                .to_string(),
        // The kernel is single-threaded; calls must not run in parallel.
        execution_mode: Some(ExecutionMode::Sequential),
        parameters: ipython_tool_schema(),
        prepare_arguments: None,
        execute,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_arg_is_clamped_to_the_allowed_range() {
        assert_eq!(timeout_arg_ms(&json!({ "code": "" })), None);
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 5 })), Some(5_000));
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 0 })), Some(1_000));
        assert_eq!(
            timeout_arg_ms(&json!({ "timeout": 3600 })),
            Some(PYTHON_REPL_TIMEOUT_MAX_S * 1000)
        );
    }

    #[test]
    fn video_blocks_keep_only_video_attachments() {
        let attachment = |mime_type: &str| KernelAttachment {
            mime_type: mime_type.to_string(),
            data: "QQ==".to_string(),
            path: None,
        };
        assert_eq!(
            video_blocks_from_attachments(&[
                attachment("image/png"),
                attachment("video/mp4"),
                attachment("application/pdf"),
                attachment("video/webm"),
            ]),
            vec![
                ToolContentBlock::Video {
                    data: "QQ==".to_string(),
                    mime_type: "video/mp4".to_string(),
                },
                ToolContentBlock::Video {
                    data: "QQ==".to_string(),
                    mime_type: "video/webm".to_string(),
                },
            ]
        );
    }

    #[test]
    fn humanize_ms_pads_the_millisecond_remainder() {
        assert_eq!(humanize_ms(500), "500ms");
        assert_eq!(humanize_ms(2000), "2s");
        assert_eq!(humanize_ms(60_000), "60s");
        assert_eq!(humanize_ms(1500), "1.500s");
        // A sub-100ms remainder must not read as tenths: 60.005s, not 60.5s.
        assert_eq!(humanize_ms(60_005), "60.005s");
    }

    #[test]
    fn sent_agent_message_json_matches_ts_wire_shape() {
        let sent = crate::kernel::shared::KernelSentAgentMessage {
            id: "agentmsg_1".to_string(),
            message: "Ping.\nThen report back.".to_string(),
            delivery_status: crate::kernel::shared::SentDeliveryStatus::Delivered,
            receiver_role: Some(crate::kernel::shared::ReceiverRole::Parent),
            target: crate::kernel::shared::SentAgentMessageTarget {
                active_session_id: "worker-active".to_string(),
                session_id: "worker-session".to_string(),
                session_name: Some("Worker".to_string()),
            },
        };
        assert_eq!(
            sent_agent_message_json(&sent),
            json!({
                "id": "agentmsg_1",
                "message": "Ping.\nThen report back.",
                "deliveryStatus": "delivered",
                "receiverRole": "parent",
                "target": {
                    "activeSessionId": "worker-active",
                    "sessionId": "worker-session",
                    "sessionName": "Worker",
                },
            })
        );
        // The queued receipt without a role or session name omits both.
        let queued = crate::kernel::shared::KernelSentAgentMessage {
            id: "agentmsg_2".to_string(),
            message: "Ping.".to_string(),
            delivery_status: crate::kernel::shared::SentDeliveryStatus::Queued,
            receiver_role: None,
            target: crate::kernel::shared::SentAgentMessageTarget {
                active_session_id: "a1".to_string(),
                session_id: "s1".to_string(),
                session_name: None,
            },
        };
        assert_eq!(
            sent_agent_message_json(&queued),
            json!({
                "id": "agentmsg_2",
                "message": "Ping.",
                "deliveryStatus": "queued",
                "target": { "activeSessionId": "a1", "sessionId": "s1" },
            })
        );
    }

    #[test]
    fn settled_cell_details_records_image_and_video_attachments() {
        let mut details = json!({ "status": "ok" });
        let result = ExecuteResult {
            attachments: vec![
                KernelAttachment {
                    mime_type: "image/png".to_string(),
                    data: "AAAA".to_string(),
                    path: Some("/tmp/plot.png".to_string()),
                },
                KernelAttachment {
                    mime_type: "video/mp4".to_string(),
                    data: "BBBBBBBB".to_string(),
                    path: None,
                },
            ],
            ..ExecuteResult::default()
        };
        settled_cell_details(&mut details, &result);
        assert_eq!(
            details["attachments"],
            json!([
                { "mimeType": "image/png", "path": "/tmp/plot.png", "bytes": 3 },
                { "mimeType": "video/mp4", "bytes": 6 },
            ])
        );
    }

    #[test]
    fn cumulative_stream_handler_accumulates_and_tail_caps_utf8_snapshots() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let on_update: OnUpdate = Arc::new({
            let seen = Arc::clone(&seen);
            move |update: ToolUpdate| {
                let text = update
                    .content
                    .into_iter()
                    .find_map(|block| match block {
                        ToolContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .unwrap_or_default();
                seen.lock().unwrap().push(text);
            }
        });

        let handler = cumulative_stream_handler(on_update, 8);
        handler("ab", "stdout");
        handler("cdé", "stdout");
        handler("12345", "stderr");

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "ab".to_string(),
                "abcdé".to_string(),
                "cdé12345".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn stop_cell_empty_whitespace_or_null_is_ignored_while_non_empty_unknown_and_non_string_fail(
    ) {
        use std::sync::{Arc, Mutex};

        struct RecordingKernel {
            events: Arc<Mutex<Vec<String>>>,
        }
        impl KernelExecutor for RecordingKernel {
            fn execute(&self, code: &str, _options: KernelExecuteOptions) -> ExecuteCellFuture {
                self.events.lock().unwrap().push(format!("execute:{code}"));
                Box::pin(async {
                    Ok(ExecuteResult {
                        stdout: "ok".to_string(),
                        ..Default::default()
                    })
                })
            }
        }
        struct IdleRecordingProvisioner {
            events: Arc<Mutex<Vec<String>>>,
        }
        impl IpythonKernelProvisioner for IdleRecordingProvisioner {
            fn ensure(
                &self,
                _on_progress: Option<BootstrapProgressHandler>,
                _signal: Option<crate::tools::tool_definition::AbortSignal>,
            ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>>
            {
                let kernel: Box<dyn KernelExecutor> = Box::new(RecordingKernel {
                    events: Arc::clone(&self.events),
                });
                Box::pin(async move { Ok(kernel) })
            }
            fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
            fn stop_cell(&self, cell_id: &str) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
                self.events.lock().unwrap().push(format!("stop:{cell_id}"));
                Box::pin(async { CellStop::NotRunning })
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let options = IpythonToolOptions {
            provisioner: Arc::new(IdleRecordingProvisioner {
                events: Arc::clone(&events),
            }),
            on_late_sent_agent_message: None,
            spin_detector: None,
        };
        let definition = create_ipython_tool_definition("", options);

        for (label, value) in [
            ("empty", json!("")),
            ("whitespace", json!("   \t ")),
            ("null", serde_json::Value::Null),
        ] {
            let result = (definition.execute)(
                label,
                json!({ "code": format!("print('{label}')"), "stop_cell": value }),
                None,
                None,
            )
            .await
            .unwrap_or_else(|err| panic!("{label} stop_cell should be ignored: {err}"));
            assert_eq!(
                result.details.as_ref().expect("details")["status"],
                json!("ok"),
                "{label}"
            );
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "execute:print('empty')".to_string(),
                "execute:print('whitespace')".to_string(),
                "execute:print('null')".to_string(),
            ]
        );

        let err = (definition.execute)(
            "bad-id",
            json!({ "code": "1 + 1", "stop_cell": "bad-id" }),
            None,
            None,
        )
        .await
        .expect_err("unknown non-empty stop_cell must still fail");
        assert_eq!(
            err.to_string(),
            "No running backgrounded cell 'bad-id', so this cell did not run."
        );

        let non_str = (definition.execute)(
            "non-str",
            json!({ "code": "1 + 1", "stop_cell": 42 }),
            None,
            None,
        )
        .await
        .expect_err("non-string stop_cell must fail");
        assert_eq!(
            non_str.to_string(),
            "python_repl stop_cell must be a string"
        );
    }

    #[tokio::test]
    async fn ipython_busy_wait_streak_warns_at_four_and_ends_the_turn_at_six() {
        use crate::tools::busy_wait::{
            BusyWaitSpinDetector, SpinAction, SPIN_END_TURN_MESSAGE, SPIN_WARNING_MESSAGE,
        };
        use std::sync::{Arc, Mutex};

        struct EchoKernel;
        impl KernelExecutor for EchoKernel {
            fn execute(&self, code: &str, _options: KernelExecuteOptions) -> ExecuteCellFuture {
                let code = code.to_string();
                Box::pin(async move {
                    Ok(ExecuteResult {
                        stdout: code,
                        ..Default::default()
                    })
                })
            }
        }
        struct BusyProvisioner;
        impl IpythonKernelProvisioner for BusyProvisioner {
            fn ensure(
                &self,
                _on_progress: Option<BootstrapProgressHandler>,
                _signal: Option<crate::tools::tool_definition::AbortSignal>,
            ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>>
            {
                let kernel: Box<dyn KernelExecutor> = Box::new(EchoKernel);
                Box::pin(async move { Ok(kernel) })
            }
            fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
            fn stop_cell(&self, _cell_id: &str) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
                Box::pin(async { CellStop::NotRunning })
            }
            fn has_background_work(&self) -> bool {
                true
            }
        }

        let detector = Arc::new(Mutex::new(BusyWaitSpinDetector::new()));
        let provisioner: Arc<BusyProvisioner> = Arc::new(BusyProvisioner);
        let options = IpythonToolOptions {
            provisioner: Arc::clone(&provisioner) as Arc<dyn IpythonKernelProvisioner>,
            on_late_sent_agent_message: None,
            spin_detector: Some(Arc::clone(&detector)),
        };
        let definition = create_ipython_tool_definition("", options);

        let run_cell = |code: &'static str| {
            let definition = definition.clone();
            async move {
                (definition.execute)("call", json!({ "code": code }), None, None)
                    .await
                    .expect("the tool call settles")
            }
        };

        for expects_warning in [false, false, false, true, false] {
            let result = run_cell("print('idle-a')").await;
            let text = result
                .content
                .first()
                .and_then(ToolContentBlock::as_text)
                .expect("the result carries text");
            assert_eq!(result.terminate, None);
            if expects_warning {
                assert!(text.contains(SPIN_WARNING_MESSAGE), "text: {text:?}");
            } else {
                assert!(!text.contains(SPIN_WARNING_MESSAGE), "text: {text:?}");
            }
        }

        let result = run_cell("print('idle-b')").await;
        let text = result
            .content
            .first()
            .and_then(ToolContentBlock::as_text)
            .expect("the result carries text");
        assert!(text.contains(SPIN_END_TURN_MESSAGE), "text: {text:?}");
        assert_eq!(result.terminate, Some(true));
        assert!(provisioner.has_background_work());
        assert_eq!(detector.lock().unwrap().streak(), 0);
        assert_eq!(
            detector
                .lock()
                .unwrap()
                .observe("msgs = await rlm.inbox.read()", true),
            SpinAction::None
        );
    }

    #[test]
    fn image_blocks_from_attachments_labels_each_image_with_its_source_path() {
        let mixed = vec![
            KernelAttachment {
                mime_type: "image/webp".to_string(),
                data: "CCC=".to_string(),
                path: None,
            },
            KernelAttachment {
                mime_type: "image/png".to_string(),
                data: "AAA=".to_string(),
                path: Some("/tmp/before.png".to_string()),
            },
            KernelAttachment {
                mime_type: "image/jpeg".to_string(),
                data: "BBB=".to_string(),
                path: Some("/tmp/after.jpg".to_string()),
            },
        ];
        let blocks = image_blocks_from_attachments(&mixed);
        assert_eq!(blocks.len(), 6);
        assert_eq!(blocks[0], ToolContentBlock::text("[Image 1]"));
        assert!(matches!(blocks[1], ToolContentBlock::Image { ref data, .. } if data == "CCC="));
        assert_eq!(
            blocks[2],
            ToolContentBlock::text("[Image 2: /tmp/before.png]")
        );
        assert!(matches!(blocks[3], ToolContentBlock::Image { ref data, .. } if data == "AAA="));
        assert_eq!(
            blocks[4],
            ToolContentBlock::text("[Image 3: /tmp/after.jpg]")
        );
        assert!(matches!(blocks[5], ToolContentBlock::Image { ref data, .. } if data == "BBB="));

        let anon_only = vec![KernelAttachment {
            mime_type: "image/png".to_string(),
            data: "DDD=".to_string(),
            path: None,
        }];
        let anon_blocks = image_blocks_from_attachments(&anon_only);
        assert_eq!(anon_blocks.len(), 1);
        assert!(
            matches!(anon_blocks[0], ToolContentBlock::Image { ref data, .. } if data == "DDD=")
        );
    }
}
