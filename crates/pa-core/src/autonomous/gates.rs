//! Autonomous quality gates: shell-command gates evaluated after each turn, with workspace
//! snapshots that suppress re-running a failing gate over an unchanged workspace.
//!
//! The snapshot's git probes run inside the session worktree, so their fixed argument sets
//! carry command-line overrides that close the ways the project's own git configuration can
//! start a program during capture: the fsmonitor hook, index-write hooks, promisor lazy
//! fetches, diff text conversion or external diff programs, and submodule reads. One
//! residual stays open and is documented on the argument sets below: `.gitattributes`
//! clean and process filters still run on modified tracked files, and no flag disables them.

use std::path::{Path, PathBuf};
use std::pin::Pin;

use sha2::{Digest, Sha256};

use super::{
    now_millis, AgentAutonomousGateFailure, AutonomousDecision, AutonomousDecisionReason,
    AutonomousGateResult, AutonomousLimitReason, AutonomousRuntimeState, GitWorktreeSnapshot,
};

/// Output cap for gate results surfaced in continuation text.
const MAX_GATE_OUTPUT_CHARS: usize = 6000;
/// Output cap for gate child processes (both streams combined per stream).
const MAX_CHILD_PROCESS_OUTPUT_BYTES: usize = 1024 * 1024;
/// Timeout for the git commands that capture a worktree snapshot.
const SNAPSHOT_TIMEOUT_MS: u64 = 10_000;

pub type GateRunFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = anyhow::Result<ChildProcessResult>> + Send + 'a>>;
pub type SnapshotFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = Option<GitWorktreeSnapshot>> + Send + 'a>>;

/// Runs gate commands and captures workspace evidence for them; tests and eval
/// harnesses implement scripted, deterministic runners.
///
/// Contract: `run_gate` always resolves (a spawn failure is an `Err`), and
/// `capture_snapshot` returning `None` means "always re-run the gate".
pub trait GateCommandRunner: Send + Sync {
    /// Run one gate command with the configured per-gate timeout.
    fn run_gate(&self, command: &str, timeout_ms: u64) -> GateRunFuture<'_>;

    /// Capture the workspace snapshot compared against the previous failed
    /// run to decide whether a failing gate is re-run.
    fn capture_snapshot(&self) -> SnapshotFuture<'_> {
        Box::pin(async { None })
    }
}

/// The product runner: the platform-selected shell in the session cwd.
#[derive(Debug, Clone)]
pub struct ShellGateRunner {
    cwd: PathBuf,
}

impl ShellGateRunner {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into() }
    }
}

impl GateCommandRunner for ShellGateRunner {
    fn run_gate(&self, command: &str, timeout_ms: u64) -> GateRunFuture<'_> {
        let command = command.to_string();
        let cwd = self.cwd.clone();
        Box::pin(async move { run_gate_command(&command, &cwd, timeout_ms).await })
    }

    fn capture_snapshot(&self) -> SnapshotFuture<'_> {
        let cwd = self.cwd.clone();
        Box::pin(async move { capture_git_worktree_snapshot(&cwd).await })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChildProcessResult {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
    pub timed_out: bool,
    pub output_truncated: bool,
}

/// Decide whether an assistant turn should be followed by a continuation:
/// gates first (a pass stops the run), then the budget limits.
pub async fn should_autonomously_continue(
    state: &mut AutonomousRuntimeState,
    stop_reason: Option<pa_types::ai::StopReason>,
    gates: &dyn GateCommandRunner,
) -> AutonomousDecision {
    use pa_types::ai::StopReason;
    if !state.enabled
        || stop_reason == Some(StopReason::Error)
        || stop_reason == Some(StopReason::Aborted)
    {
        return AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::NotNeeded,
        };
    }
    let gate_result = refresh_autonomous_quality_gates(state, gates).await;
    let limit_reason = autonomous_limit_reason_now(state);
    match gate_result {
        Some(AutonomousGateResult::Passed) => AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::NotNeeded,
        },
        Some(AutonomousGateResult::RetryExhausted) => AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::LimitReached,
        },
        None if limit_reason.is_some() => AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::LimitReached,
        },
        Some(AutonomousGateResult::Failed) => {
            if limit_reason.is_some() {
                AutonomousDecision {
                    should_continue: false,
                    reason: AutonomousDecisionReason::LimitReached,
                }
            } else {
                AutonomousDecision {
                    should_continue: true,
                    reason: AutonomousDecisionReason::GateFailed,
                }
            }
        }
        None => AutonomousDecision {
            should_continue: true,
            reason: AutonomousDecisionReason::MissingTerminalEvidence,
        },
    }
}

fn autonomous_limit_reason_now(state: &AutonomousRuntimeState) -> Option<AutonomousLimitReason> {
    super::autonomous_limit_reason(state, now_millis())
}

/// Run the configured gates when enabled; `None` when no gates apply.
async fn refresh_autonomous_quality_gates(
    state: &mut AutonomousRuntimeState,
    gates: &dyn GateCommandRunner,
) -> Option<AutonomousGateResult> {
    if !state.enabled || state.gates.commands.is_empty() {
        return None;
    }
    Some(run_autonomous_quality_gates(state, gates).await)
}

/// Evaluate every configured gate in order; the first failure wins.
async fn run_autonomous_quality_gates(
    state: &mut AutonomousRuntimeState,
    gates: &dyn GateCommandRunner,
) -> AutonomousGateResult {
    let commands = state.gates.commands.clone();
    let max_retries = state.gates.max_retries;
    let gate_timeout_ms = state.gates.timeout_ms;
    for command in &commands {
        // A failed gate is not re-run over an unchanged workspace: the
        // snapshot taken after the failure must differ first.
        let current_snapshot = gates.capture_snapshot().await;
        let same_failure = state
            .last_gate_failure
            .as_ref()
            .is_some_and(|failure| &failure.command == command)
            && state.last_gate_failure_snapshot.is_some()
            && snapshots_equal(
                current_snapshot.as_ref(),
                state.last_gate_failure_snapshot.as_ref(),
            );
        if same_failure {
            let attempt = state.gate_attempts.get(command).copied().unwrap_or(
                state
                    .last_gate_failure
                    .as_ref()
                    .map_or(0, |failure| failure.attempt),
            ) + 1;
            state.gate_attempts.insert(command.clone(), attempt);
            let mut failure = state.last_gate_failure.clone().unwrap();
            failure.attempt = attempt;
            failure.exit_text =
                "not rerun: workspace unchanged since previous failed gate".to_string();
            failure.output = "The autonomous gate was not rerun because the workspace has not changed since this failure. Edit source files, tests, or a blocker artifact before attempting to finish again.".to_string();
            state.last_gate_failure = Some(failure);
            return gate_attempt_result(attempt, max_retries);
        }
        let result = gates.run_gate(command, gate_timeout_ms).await;
        let Ok(result) = result else {
            // A spawn/IO failure counts as a failed attempt.
            let attempt = state.gate_attempts.get(command).copied().unwrap_or(0) + 1;
            state.gate_attempts.insert(command.clone(), attempt);
            state.last_gate_failure = Some(AgentAutonomousGateFailure {
                command: command.clone(),
                attempt,
                exit_text: "failed to run".to_string(),
                output: String::new(),
            });
            state.last_gate_failure_snapshot = None;
            return gate_attempt_result(attempt, max_retries);
        };
        if result.status == Some(0) && result.error.is_none() && !result.timed_out {
            state.gate_attempts.insert(command.clone(), 0);
            if state
                .last_gate_failure
                .as_ref()
                .is_some_and(|failure| &failure.command == command)
            {
                state.last_gate_failure = None;
                state.last_gate_failure_snapshot = None;
            }
            continue;
        }
        let attempt = state.gate_attempts.get(command).copied().unwrap_or(0) + 1;
        state.gate_attempts.insert(command.clone(), attempt);
        let output = [result.stdout.clone(), result.stderr.clone()]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        state.last_gate_failure = Some(AgentAutonomousGateFailure {
            command: command.clone(),
            attempt,
            exit_text: format_process_exit(&result),
            output: truncate_gate_output(&output, result.output_truncated),
        });
        state.last_gate_failure_snapshot = gates.capture_snapshot().await;
        return gate_attempt_result(attempt, max_retries);
    }
    state.last_gate_failure = None;
    state.last_gate_failure_snapshot = None;
    AutonomousGateResult::Passed
}

/// Failed attempts within the retry window continue; past it, exhausted.
fn gate_attempt_result(attempt: u64, max_retries: u64) -> AutonomousGateResult {
    if attempt > max_retries {
        AutonomousGateResult::RetryExhausted
    } else {
        AutonomousGateResult::Failed
    }
}

fn snapshots_equal(a: Option<&GitWorktreeSnapshot>, b: Option<&GitWorktreeSnapshot>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.status == b.status && a.diff == b.diff && a.untracked_hash == b.untracked_hash)
}

fn format_process_exit(result: &ChildProcessResult) -> String {
    if result.timed_out {
        return "timed out".to_string();
    }
    if let Some(error) = &result.error {
        return error.clone();
    }
    match result.status {
        Some(code) => format!("exited with code {code}"),
        None => "killed by signal".to_string(),
    }
}

fn truncate_gate_output(output: &str, was_truncated: bool) -> String {
    if output.chars().count() <= MAX_GATE_OUTPUT_CHARS && !was_truncated {
        return output.to_string();
    }
    let prefix: String = output.chars().take(MAX_GATE_OUTPUT_CHARS).collect();
    format!("{prefix}\n... [truncated]")
}

/// Pathspec entries excluded from gate snapshots: harness workspaces churn
/// in these paths between attempts, and none of them is gate-relevant work.
const SNAPSHOT_EXCLUDES: [&str; 6] = [
    "verification",
    "target",
    ".vf-prime-agent",
    "Cargo.lock",
    "submission.tar.gz",
    "runner_args.log",
];

/// Overrides every snapshot probe starts with. The `-c` keys are command-line configuration:
/// they outrank repository, worktree and included config, and reach git's own child
/// processes (submodule probes included) through `GIT_CONFIG_PARAMETERS`.
///
/// - `core.fsmonitor=false` - the fsmonitor hook would otherwise run on the index refresh;
/// - `diff.autoRefreshIndex=false` and `--no-optional-locks` - the probes never write the
///   index, so no index-write hook runs, whether `core.hooksPath` or a config-based
///   `hook.<name>` names it, and the user's index stays untouched.
///
/// `.gitattributes` clean/process filters still run on modified tracked files, in the
/// repository and inside its submodules; no flag disables them.
const SNAPSHOT_GIT_OVERRIDES: [&str; 5] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "diff.autoRefreshIndex=false",
    "--no-optional-locks",
];

/// `--ignore-submodules=none` keeps submodule edits and gitlink bumps visible
/// to the status probe whatever the repository's ignore keys say.
const SNAPSHOT_STATUS_ARGS: [&str; 6] = [
    "status",
    "--porcelain=v1",
    "-z",
    "-uall",
    "--no-renames",
    "--ignore-submodules=none",
];

/// Neither a text conversion driver nor an external diff program may start;
/// `--submodule=short` reports submodule changes as commit ids, so no submodule
/// diff (or its textconv) runs while edits and gitlink bumps stay visible;
/// `--ignore-submodules=none` stops the repository's ignore keys from hiding
/// them from either probe.
const SNAPSHOT_DIFF_ARGS: [&str; 7] = [
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--submodule=short",
    "--binary",
    "HEAD",
    "--ignore-submodules=none",
];

/// Snapshot the git worktree state: porcelain status, the HEAD diff, and a content
/// hash of untracked files. `None` when any capture step fails.
pub async fn capture_git_worktree_snapshot(cwd: &Path) -> Option<GitWorktreeSnapshot> {
    if !cwd.is_dir() {
        return None;
    }
    let mut pathspec: Vec<String> = vec!["--".to_string(), ".".to_string()];
    for exclude in SNAPSHOT_EXCLUDES {
        pathspec.push(format!(":(exclude){exclude}"));
    }
    let status = run_git(&SNAPSHOT_STATUS_ARGS, &pathspec, cwd).await?;
    let diff = run_git(&SNAPSHOT_DIFF_ARGS, &pathspec, cwd).await?;
    let untracked_hash = hash_untracked_files(cwd, &status);
    Some(GitWorktreeSnapshot {
        status,
        diff,
        untracked_hash,
    })
}

/// One git invocation: `None` on any non-zero exit, timeout, or truncation.
async fn run_git(command: &[&str], pathspec: &[String], cwd: &Path) -> Option<String> {
    let mut args: Vec<String> = SNAPSHOT_GIT_OVERRIDES
        .iter()
        .chain(command)
        .map(std::string::ToString::to_string)
        .collect();
    args.extend(pathspec.iter().cloned());
    // A promisor lazy fetch would run a repository-chosen transport (uploadpack,
    // ssh or ext command, remote helper). GIT_ALLOW_PROTOCOL is a positive list
    // that overrides every `protocol.*` key: the empty list permits no transport,
    // so a repository URL like `none::x` fails closed. A name in the list allows
    // that protocol, including on the gits where GIT_NO_LAZY_FETCH (git >= 2.44)
    // does nothing and this list is the whole guard.
    let result = run_child_process(
        "git",
        &args,
        cwd,
        SNAPSHOT_TIMEOUT_MS,
        &[("GIT_ALLOW_PROTOCOL", ""), ("GIT_NO_LAZY_FETCH", "1")],
    )
    .await
    .ok()?;
    if result.status != Some(0)
        || result.error.is_some()
        || result.timed_out
        || result.output_truncated
    {
        return None;
    }
    Some(result.stdout)
}

/// Aggregate content hash over the untracked files named in a porcelain
/// status stream: path, then file/symlink/other digest, NUL-separated.
fn hash_untracked_files(cwd: &Path, status: &str) -> String {
    let mut aggregate = Sha256::new();
    for path in untracked_paths_from_status(status) {
        aggregate.update(path.as_bytes());
        aggregate.update([0]);
        aggregate.update(hash_untracked_path(&cwd.join(path)).as_bytes());
        aggregate.update([0]);
    }
    hex::encode(aggregate.finalize())
}

fn untracked_paths_from_status(status: &str) -> Vec<String> {
    let mut paths: Vec<String> = status
        .split('\0')
        .filter(|entry| entry.starts_with("?? "))
        .map(|entry| entry[3..].to_string())
        .collect();
    paths.sort();
    paths
}

/// Digest of one untracked path: symlink target, file content, or metadata for everything else;
/// capture failures hash their message.
fn hash_untracked_path(path: &Path) -> String {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return "missing".to_string();
    };
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_or_else(
            |error| error.to_string(),
            |target| target.to_string_lossy().to_string(),
        );
        return format!("symlink:{target}");
    }
    if !metadata.is_file() {
        return format!(
            "other:{}:{}",
            metadata.len(),
            metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_millis())
        );
    }
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            format!("file:{}", hex::encode(hasher.finalize()))
        }
        Err(error) => format!("error:{error}"),
    }
}

/// Run a child process with a timeout, draining both output pipes
/// concurrently (a chatty command cannot wedge the wait on a full pipe);
/// `envs` are extra environment entries for the child.
async fn run_child_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    envs: &[(&str, &str)],
) -> anyhow::Result<ChildProcessResult> {
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .envs(envs.iter().copied())
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = read_pipe_capped(child.stdout.take());
    let stderr = read_pipe_capped(child.stderr.take());
    let timeout = tokio::time::Duration::from_millis(timeout_ms.max(1));
    let wait = async {
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(status)
    };
    tokio::select! {
        status = wait => {
            let status = status.map_err(|error| anyhow::anyhow!("{error}"))?;
            let (stdout, stdout_truncated) = stdout.await;
            let (stderr, stderr_truncated) = stderr.await;
            Ok(ChildProcessResult {
                status: status.code(),
                stdout,
                stderr,
                error: None,
                timed_out: false,
                output_truncated: stdout_truncated || stderr_truncated,
            })
        }
        () = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            let (stdout, stdout_truncated) = stdout.await;
            let (stderr, stderr_truncated) = stderr.await;
            Ok(ChildProcessResult {
                status: None,
                stdout,
                stderr,
                error: None,
                timed_out: true,
                output_truncated: stdout_truncated || stderr_truncated,
            })
        }
    }
}

/// Run a shell gate command with the configured timeout and output caps.
pub async fn run_gate_command(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
) -> anyhow::Result<ChildProcessResult> {
    let shell = crate::platform::get_shell_config(None)?;
    let mut args = shell.args;
    args.push(command.to_string());
    run_child_process(&shell.shell, &args, cwd, timeout_ms, &[]).await
}

/// Read one output pipe to EOF, keeping at most `cap` bytes of text; the
/// remainder is drained so a full pipe never blocks the child. The bytes are
/// decoded once at the end, so a character split across two reads survives.
async fn read_pipe_capped<R: tokio::io::AsyncRead + Unpin>(mut pipe: Option<R>) -> (String, bool) {
    use tokio::io::AsyncReadExt;
    let cap = MAX_CHILD_PROCESS_OUTPUT_BYTES;
    let mut kept: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    if let Some(pipe) = pipe.as_mut() {
        loop {
            match pipe.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let room = cap.saturating_sub(kept.len());
                    if read > room {
                        truncated = true;
                    }
                    kept.extend_from_slice(&buffer[..read.min(room)]);
                }
            }
        }
    }
    if truncated {
        // The cap may have cut the last character short; drop its partial bytes.
        if let Some(last) = kept.utf8_chunks().last() {
            let partial = last.invalid().len();
            kept.truncate(kept.len() - partial);
        }
    }
    (String::from_utf8_lossy(&kept).into_owned(), truncated)
}

#[cfg(test)]
mod tests;
