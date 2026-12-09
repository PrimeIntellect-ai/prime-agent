pub mod commands;
pub mod model_commands;
pub mod prompt_commands;
pub mod protocol;
pub mod session;
pub mod session_commands;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::Value;
use tokio::io::AsyncBufReadExt;

use protocol::{ParsedLine, RpcCommand};
use session::{RpcEngineFactory, RpcEngineHandle, RpcSession};

/// Everything the composition root hands the mode.
pub struct RpcOptions {
    /// The assembled engine the connection adopts first.
    pub engine: RpcEngineHandle,
    /// The whole-session replacement seam (`new_session` / `switch_session` / `fork`), when wired.
    pub engine_factory: Option<RpcEngineFactory>,
    /// The session's cwd (the engine replacement reads it).
    pub cwd: std::path::PathBuf,
    /// The agent dir (model registry auth).
    pub agent_dir: std::path::PathBuf,
    /// The CLI autonomous flags seeding the host-owned autonomous state (`None` starts disabled).
    pub autonomous_config: Option<pa_core::autonomous::AgentAutonomousConfig>,
}

/// The ordered stdout writer: one queue for responses and events, in
/// publication order. The queue depth is tracked so exit paths drain.
#[derive(Clone)]
pub struct LineWriter {
    tx: tokio::sync::mpsc::UnboundedSender<Value>,
    /// Frames queued but not yet written by the writer task (incremented
    /// on `write`, decremented once the task wrote the frame).
    pending: Arc<AtomicUsize>,
}

impl LineWriter {
    fn spawn() -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let pending = Arc::new(AtomicUsize::new(0));
        let task_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut stdout = tokio::io::stdout();
            while let Some(frame) = rx.recv().await {
                if let Ok(mut line) = serde_json::to_string(&frame) {
                    line.push('\n');
                    let _ = stdout.write_all(line.as_bytes()).await;
                    let _ = stdout.flush().await;
                }
                task_pending.fetch_sub(1, Ordering::SeqCst);
            }
        });
        Self { tx, pending }
    }

    pub fn write(&self, frame: Value) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(frame);
    }

    pub async fn drain(&self) {
        while self.pending.load(Ordering::SeqCst) > 0 {
            tokio::task::yield_now().await;
        }
    }

    pub async fn drain_bounded(&self) {
        self.drain_within(std::time::Duration::from_secs(2)).await;
    }

    pub async fn drain_within(&self, budget: std::time::Duration) {
        let deadline = std::time::Instant::now() + budget;
        while self.pending.load(Ordering::SeqCst) > 0 {
            if std::time::Instant::now() >= deadline {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
}

pub(crate) const COMPACT_FRAME_FLUSH_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(50);

#[cfg(unix)]
const SIGTERM_EXIT: i32 = 143;
#[cfg(unix)]
const SIGHUP_EXIT: i32 = 129;

#[cfg(unix)]
fn exit_with(code: i32) -> ! {
    std::process::exit(code);
}

/// Windows delivers no SIGTERM/SIGHUP to a console-less process.
#[cfg(not(unix))]
fn spawn_signal_handlers(_session: &Arc<RpcSession>, _writer: LineWriter) {}

/// # Errors
pub async fn run_rpc_mode(options: RpcOptions) -> anyhow::Result<i32> {
    let writer = LineWriter::spawn();
    let initial_goal = options.engine.engine.goal_state().await;
    let session =
        Arc::new(RpcSession::adopt(options.engine, options.engine_factory, writer.clone()).await);
    let state = Arc::new(commands::RpcState {
        session: Arc::clone(&session),
        writer: writer.clone(),
        cwd: options.cwd,
        agent_dir: options.agent_dir.clone(),
        compacting: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        autonomous: Arc::new(tokio::sync::Mutex::new(
            pa_core::autonomous::create_autonomous_runtime_state(
                options.autonomous_config.as_ref(),
                None,
            ),
        )),
        last_goal: Arc::new(tokio::sync::Mutex::new(initial_goal)),
        queue_pump: Arc::new(tokio::sync::Mutex::new(())),
        pump_suspended: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        model_ops: Arc::new(tokio::sync::Mutex::new(())),
        session_ops: Arc::new(tokio::sync::Mutex::new(())),
    });
    commands::serve_background_bash_wakes(&state);
    tokio::spawn(async move {
        let auth = pa_core::auth::AuthStorage::create(&options.agent_dir);
        let mut registry =
            pa_core::models::ModelRegistry::create(auth, options.agent_dir.join("models.json"));
        let _ = registry.refresh_available_models().await;
    });
    spawn_signal_handlers(&session, writer.clone());
    Ok(serve_stdin(state).await)
}

#[cfg(unix)]
fn spawn_signal_handlers(session: &Arc<RpcSession>, writer: LineWriter) {
    use tokio::signal::unix::{signal, SignalKind};
    let terminate_session = Arc::clone(session);
    let terminate_writer = writer.clone();
    tokio::spawn(async move {
        if let Ok(mut stream) = signal(SignalKind::terminate()) {
            stream.recv().await;
            terminate_session.fire_shutdown();
            let _replacement = terminate_session.replacement_lease().await;
            let engine = terminate_session.handle().await.engine.clone();
            terminate_session.retire_pumps();
            engine.session.agent().abort();
            terminate_session.dispose().await;
            terminate_writer.drain_bounded().await;
            exit_with(SIGTERM_EXIT);
        }
    });
    let hangup_session = Arc::clone(session);
    let hangup_writer = writer;
    tokio::spawn(async move {
        if let Ok(mut stream) = signal(SignalKind::hangup()) {
            stream.recv().await;
            hangup_session.fire_shutdown();
            let _replacement = hangup_session.replacement_lease().await;
            let engine = hangup_session.handle().await.engine.clone();
            hangup_session.retire_pumps();
            engine.session.agent().abort();
            hangup_session.dispose().await;
            hangup_writer.drain_bounded().await;
            exit_with(SIGHUP_EXIT);
        }
    });
}

async fn serve_stdin(state: Arc<commands::RpcState>) -> i32 {
    let mut prompt_tail: Option<tokio::sync::oneshot::Receiver<()>> = None;
    let mut pending = tokio::task::JoinSet::new();
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        match protocol::parse_line(&line) {
            ParsedLine::ParseError(response) => state.writer.write(response),
            ParsedLine::Command(command) => {
                let state = Arc::clone(&state);
                let is_prompt = command.command == "prompt";
                let previous = if is_prompt { prompt_tail.take() } else { None };
                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                if is_prompt {
                    prompt_tail = Some(done_rx);
                }
                pending.spawn(async move {
                    if let Some(previous) = previous {
                        let _ = previous.await;
                    }
                    dispatch_one(state, command).await;
                    let _ = done_tx.send(());
                });
            }
        }
    }
    while pending.join_next().await.is_some() {}
    {
        let _pump = state.queue_pump.lock().await;
        state.session.dispose().await;
    }
    state.writer.drain().await;
    0
}

async fn dispatch_one(state: Arc<commands::RpcState>, command: RpcCommand) {
    if command.command != "prompt" {
        let response = commands::handle_command(&state, command).await;
        state.writer.write(response);
        return;
    }
    state.session.set_prompt_response_pending(true).await;
    let response = commands::handle_command(&state, command).await;
    state.writer.write(response);
    state.session.flush_connection_events().await;
}
