//! Headless evaluation task execution.
//!
//! Every task runs in its own workspace inside an isolated agent directory
//! whose global harness state is the state under evaluation, so candidate
//! harness edits cannot touch the live agent directory and no session is
//! persisted.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde_json::{Map, Value};

use super::history::{EvalRunReport, EvalTaskResult};
use super::suite::{harness_state_fingerprint, EvalTask, LoadedSuite};
use crate::platform::perms::{restrict_dir, restrict_file, set_private_mode};
use crate::platform::process::{kill_process_group_or_pid, set_new_process_group};
use crate::platform::shell::get_shell_config;
use crate::refinement::{save_harness_state, HarnessState};

/// Verifier command budget, in seconds, independent of the agent timeout.
const VERIFY_TIMEOUT_SECS: u64 = 60;
/// Upper bound on captured diagnostic text per failure.
const MAX_DETAIL_CHARS: usize = 2_000;

/// What one agent invocation produced.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentRunOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub error: Option<String>,
}

/// Everything a task runner needs to launch the agent for one task.
pub struct EvalTaskContext<'a> {
    pub workspace: &'a Path,
    /// Isolated agent directory containing the staged harness state.
    pub agent_dir: &'a Path,
    /// Scratch directory for child logs and session files.
    pub scratch_dir: &'a Path,
    /// Files the runner captures the agent's stdout and stderr into.
    pub agent_stdout: &'a Path,
    pub agent_stderr: &'a Path,
    pub timeout: Duration,
}

/// Launches the agent for one evaluation task.
pub trait AgentTaskRunner: Send + Sync {
    /// Run the agent for `task` in `context` and report how the process ended.
    fn run_agent(&self, task: &EvalTask, context: &EvalTaskContext<'_>) -> AgentRunOutcome;

    /// Stable identity (model, provider) for reusing cached baseline reports.
    /// `None` disables baseline caching for this runner.
    fn cache_key(&self) -> Option<String> {
        None
    }
}

/// Runner identity plus timeout used as the baseline-cache key suffix.
pub(crate) fn effective_runner_key(
    runner: &dyn AgentTaskRunner,
    default_timeout_secs: u64,
) -> Option<String> {
    runner
        .cache_key()
        .map(|key| format!("{key};timeout={default_timeout_secs}"))
}

/// Real runner: spawns the `prime-agent` binary in headless print mode.
#[derive(Debug, Clone)]
pub struct ProcessTaskRunner {
    pub binary: PathBuf,
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl ProcessTaskRunner {
    /// Resolve the current executable as the runner binary.
    ///
    /// # Errors
    ///
    /// Returns an error when the current executable path cannot be resolved.
    pub fn current_exe() -> anyhow::Result<Self> {
        Ok(Self {
            binary: std::env::current_exe().context("resolve the prime-agent binary")?,
            provider: None,
            model: None,
        })
    }

    /// Set explicit provider and model flags for the task sessions.
    #[must_use]
    pub fn with_model(mut self, provider: impl Into<String>, model: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self.model = Some(model.into());
        self
    }
}

impl AgentTaskRunner for ProcessTaskRunner {
    fn cache_key(&self) -> Option<String> {
        (self.provider.is_some() || self.model.is_some())
            .then(|| format!("provider={:?};model={:?}", self.provider, self.model))
    }

    fn run_agent(&self, task: &EvalTask, context: &EvalTaskContext<'_>) -> AgentRunOutcome {
        let sessions = context.scratch_dir.join("sessions");
        if let Err(error) = std::fs::create_dir_all(&sessions) {
            return AgentRunOutcome {
                exit_code: None,
                timed_out: false,
                error: Some(format!("create task session directory: {error}")),
            };
        }
        let mut command = Command::new(&self.binary);
        command
            .arg("--print")
            .arg("--no-session")
            .arg("--mode")
            .arg("text")
            .arg("--cwd")
            .arg(context.workspace);
        if let Some(provider) = &self.provider {
            command.arg("--provider").arg(provider);
        }
        if let Some(model) = &self.model {
            command.arg("--model").arg(model);
        }
        command.arg("--").arg(&task.prompt);
        command.current_dir(context.workspace);
        command
            .env("PRIME_AGENT_CODING_AGENT_DIR", context.agent_dir)
            .env("PRIME_AGENT_SESSION_DIR", &sessions)
            .env("PRIME_AGENT_CODING_AGENT_SESSION_DIR", &sessions)
            .env(
                "PRIME_AGENT_DAEMON_SOCKET",
                context.scratch_dir.join("no-daemon.sock"),
            )
            .env("DO_NOT_TRACK", "1")
            .env("PRIME_AGENT_TELEMETRY", "0")
            .env_remove("RLM_DEPTH")
            .env_remove("RLM_MAX_DEPTH");
        match run_command(
            command,
            context.timeout,
            context.agent_stdout,
            context.agent_stderr,
        ) {
            Ok(outcome) => AgentRunOutcome {
                exit_code: outcome.exit_code,
                timed_out: outcome.timed_out,
                error: if outcome.timed_out {
                    Some(format!(
                        "agent timed out after {}s",
                        context.timeout.as_secs()
                    ))
                } else if outcome.exit_code == Some(0) {
                    None
                } else {
                    let detail = failure_detail(&outcome);
                    Some(format!(
                        "agent exited with code {}: {detail}",
                        outcome
                            .exit_code
                            .map_or_else(|| "signal".to_string(), |code| code.to_string())
                    ))
                },
            },
            Err(error) => AgentRunOutcome {
                exit_code: None,
                timed_out: false,
                error: Some(format!("spawn evaluation agent: {error}")),
            },
        }
    }
}

/// Inputs for one suite run against one harness state.
pub struct SuiteRunRequest<'a> {
    pub suite: &'a LoadedSuite,
    pub harness_state: &'a HarnessState,
    /// Source agent directory whose settings, auth, and models are staged.
    pub agent_dir: Option<&'a Path>,
    pub default_timeout_secs: u64,
    pub runner: &'a dyn AgentTaskRunner,
}

/// Run every task in the suite and score the harness state.
///
/// # Errors
///
/// Returns an error when the isolated workspace cannot be staged (temp
/// directory, agent settings, or harness state write failures). Task-level
/// failures are reported in the returned report.
pub fn run_suite(request: &SuiteRunRequest<'_>) -> anyhow::Result<EvalRunReport> {
    let started = Instant::now();
    let root = TempRoot::create()?;
    let agent_dir = root.path().join("agent");
    stage_agent_dir(request.agent_dir, &agent_dir, request.harness_state)?;
    let mut tasks = Vec::with_capacity(request.suite.suite.tasks.len());
    for (index, task) in request.suite.suite.tasks.iter().enumerate() {
        let outcome =
            run_task(request, task, index, root.path(), &agent_dir).unwrap_or_else(|error| {
                EvalTaskResult {
                    id: task.id.clone(),
                    passed: false,
                    duration_ms: 0,
                    error: Some(error.to_string()),
                }
            });
        tasks.push(outcome);
    }
    let passed = tasks.iter().filter(|task| task.passed).count();
    Ok(EvalRunReport {
        suite: request.suite.suite.name.clone(),
        suite_fingerprint: request.suite.fingerprint.clone(),
        passed,
        total: tasks.len(),
        duration_ms: elapsed_ms(started),
        tasks,
        state_fingerprint: harness_state_fingerprint(request.harness_state),
        runner_key: effective_runner_key(request.runner, request.default_timeout_secs),
    })
}

fn run_task(
    request: &SuiteRunRequest<'_>,
    task: &EvalTask,
    index: usize,
    root: &Path,
    agent_dir: &Path,
) -> anyhow::Result<EvalTaskResult> {
    let started = Instant::now();
    let task_dir = root.join(format!("task-{index}-{}", task.id));
    let workspace = task_dir.join("workspace");
    let scratch = task_dir.join("scratch");
    std::fs::create_dir_all(&workspace)?;
    std::fs::create_dir_all(&scratch)?;
    for (relative, content) in &task.files {
        let path = workspace.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, content)?;
    }
    let timeout = Duration::from_secs(
        task.timeout_secs
            .unwrap_or(request.default_timeout_secs)
            .max(1),
    );
    let agent_stdout = scratch.join("agent.stdout.log");
    let agent_stderr = scratch.join("agent.stderr.log");
    let context = EvalTaskContext {
        workspace: &workspace,
        agent_dir,
        scratch_dir: &scratch,
        agent_stdout: &agent_stdout,
        agent_stderr: &agent_stderr,
        timeout,
    };
    let agent = request.runner.run_agent(task, &context);
    if agent.timed_out || agent.exit_code != Some(0) {
        let error = agent.error.unwrap_or_else(|| {
            format!(
                "agent exited with code {}",
                agent
                    .exit_code
                    .map_or_else(|| "signal".to_string(), |code| code.to_string())
            )
        });
        return Ok(EvalTaskResult {
            id: task.id.clone(),
            passed: false,
            duration_ms: elapsed_ms(started),
            error: Some(error),
        });
    }
    let shell = get_shell_config(None).context("resolve shell for task verifier")?;
    let mut command = Command::new(&shell.shell);
    command.args(&shell.args).arg(&task.verify);
    command.current_dir(&workspace);
    command
        .env("PRIME_AGENT_EVAL_WORKDIR", &workspace)
        .env("PRIME_AGENT_EVAL_AGENT_STDOUT", &agent_stdout)
        .env("PRIME_AGENT_EVAL_AGENT_STDERR", &agent_stderr);
    let stdout = scratch.join("verify.stdout.log");
    let stderr = scratch.join("verify.stderr.log");
    let outcome = run_command(
        command,
        Duration::from_secs(VERIFY_TIMEOUT_SECS),
        &stdout,
        &stderr,
    )
    .context("run task verifier")?;
    if outcome.timed_out {
        return Ok(EvalTaskResult {
            id: task.id.clone(),
            passed: false,
            duration_ms: elapsed_ms(started),
            error: Some(format!("verifier timed out after {VERIFY_TIMEOUT_SECS}s")),
        });
    }
    if outcome.exit_code != Some(0) {
        return Ok(EvalTaskResult {
            id: task.id.clone(),
            passed: false,
            duration_ms: elapsed_ms(started),
            error: Some(format!(
                "verifier exited with code {}: {}",
                outcome
                    .exit_code
                    .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                failure_detail(&outcome)
            )),
        });
    }
    Ok(EvalTaskResult {
        id: task.id.clone(),
        passed: true,
        duration_ms: elapsed_ms(started),
        error: None,
    })
}

struct CommandOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

fn run_command(
    mut command: Command,
    timeout: Duration,
    stdout_path: &Path,
    stderr_path: &Path,
) -> std::io::Result<CommandOutcome> {
    let stdout = std::fs::File::create(stdout_path)?;
    let stderr = std::fs::File::create(stderr_path)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    set_new_process_group(&mut command);
    let mut child = command.spawn()?;
    let pid = child.id();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() >= timeout {
            let _ = kill_process_group_or_pid(pid as i32);
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(CommandOutcome {
        exit_code: status.and_then(|status| status.code()),
        timed_out: status.is_none(),
        stdout: read_tail(stdout_path),
        stderr: read_tail(stderr_path),
    })
}

fn stage_agent_dir(
    source: Option<&Path>,
    staged: &Path,
    state: &HarnessState,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(staged)?;
    restrict_dir(staged)?;
    let settings = staged_settings(source)?;
    write_private(&staged.join("settings.json"), settings.as_bytes())?;
    if let Some(source) = source {
        for name in ["auth.json", "models.json"] {
            let from = source.join(name);
            if from.is_file() {
                let bytes = std::fs::read(&from)?;
                write_private(&staged.join(name), &bytes)?;
            }
        }
    }
    save_harness_state(&staged.join("harness"), state)?;
    Ok(())
}

fn staged_settings(source: Option<&Path>) -> anyhow::Result<String> {
    let mut root = source
        .and_then(|dir| std::fs::read_to_string(dir.join("settings.json")).ok())
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    root.insert("harnessRefinements".to_string(), Value::Bool(true));
    set_nested_flag(&mut root, "harnessEval", "enabled", false);
    set_nested_flag(&mut root, "autoRefine", "enabled", false);
    set_nested_flag(&mut root, "agentTraces", "enabled", false);
    set_nested_flag(&mut root, "telemetry", "enabled", false);
    Ok(serde_json::to_string_pretty(&Value::Object(root))?)
}

fn set_nested_flag(root: &mut Map<String, Value>, section: &str, flag: &str, value: bool) {
    let entry = root
        .entry(section.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Some(object) = entry.as_object_mut() {
        object.insert(flag.to_string(), Value::Bool(value));
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    set_private_mode(&mut options);
    let mut file = options.open(path)?;
    let _ = restrict_file(path);
    file.write_all(bytes)
}

fn read_tail(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= MAX_DETAIL_CHARS {
        return trimmed.to_string();
    }
    let skip = count - MAX_DETAIL_CHARS;
    format!("...{}", trimmed.chars().skip(skip).collect::<String>())
}

fn failure_detail(outcome: &CommandOutcome) -> String {
    let stderr = outcome.stderr.trim();
    let stdout = outcome.stdout.trim();
    match (stderr.is_empty(), stdout.is_empty()) {
        (false, _) => stderr.to_string(),
        (true, false) => stdout.to_string(),
        (true, true) => "no output".to_string(),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn create() -> anyhow::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "prime-agent-eval-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&path)?;
        let _ = restrict_dir(&path);
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
