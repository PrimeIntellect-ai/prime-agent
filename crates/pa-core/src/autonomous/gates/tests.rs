use super::*;
use crate::autonomous::{
    create_autonomous_runtime_state, AgentAutonomousConfig, AgentAutonomousGateConfig,
    AutonomousDecisionReason,
};
use pa_types::ai::StopReason;

fn config(enabled: bool) -> AgentAutonomousConfig {
    AgentAutonomousConfig {
        enabled: Some(enabled),
        ..Default::default()
    }
}

/// A scripted runner: fixed results per command, optional snapshots
/// (an absent snapshot never suppresses a re-run).
struct ScriptedRunner {
    results: Vec<ChildProcessResult>,
    snapshots: Vec<Option<GitWorktreeSnapshot>>,
}

impl GateCommandRunner for ScriptedRunner {
    fn run_gate(&self, _command: &str, _timeout_ms: u64) -> GateRunFuture<'_> {
        let result = self.results.first().cloned().unwrap_or_default();
        Box::pin(async move { Ok(result) })
    }

    fn capture_snapshot(&self) -> SnapshotFuture<'_> {
        let snapshot = self.snapshots.first().cloned().flatten();
        Box::pin(async { snapshot })
    }
}

fn ok_gates() -> ScriptedRunner {
    ScriptedRunner {
        results: vec![ChildProcessResult {
            status: Some(0),
            ..Default::default()
        }],
        snapshots: vec![None],
    }
}

fn failing_gates() -> ScriptedRunner {
    ScriptedRunner {
        results: vec![ChildProcessResult {
            status: Some(1),
            stdout: "boom\n".to_string(),
            stderr: String::new(),
            ..Default::default()
        }],
        snapshots: vec![Some(GitWorktreeSnapshot::default())],
    }
}

#[tokio::test]
async fn decisions_without_gates() {
    let mut state = create_autonomous_runtime_state(Some(&config(true)), None);
    let decision =
        should_autonomously_continue(&mut state, Some(StopReason::Stop), &ok_gates()).await;
    assert!(decision.should_continue);
    assert_eq!(
        decision.reason,
        AutonomousDecisionReason::MissingTerminalEvidence
    );
    let stopped =
        should_autonomously_continue(&mut state, Some(StopReason::Error), &ok_gates()).await;
    assert!(!stopped.should_continue);
    let aborted =
        should_autonomously_continue(&mut state, Some(StopReason::Aborted), &ok_gates()).await;
    assert!(!aborted.should_continue);
    state.enabled = false;
    let disabled =
        should_autonomously_continue(&mut state, Some(StopReason::Stop), &ok_gates()).await;
    assert!(!disabled.should_continue);
}

#[tokio::test]
async fn gate_results_drive_decisions() {
    let mut state = create_autonomous_runtime_state(
        Some(&AgentAutonomousConfig {
            enabled: Some(true),
            gates: Some(AgentAutonomousGateConfig {
                commands: Some(vec!["make check".to_string()]),
                max_retries: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }),
        None,
    );
    let failed =
        should_autonomously_continue(&mut state, Some(StopReason::Stop), &failing_gates()).await;
    assert!(failed.should_continue);
    assert_eq!(failed.reason, AutonomousDecisionReason::GateFailed);
    let failure = state.last_gate_failure.clone().unwrap();
    assert_eq!(failure.command, "make check");
    assert_eq!(failure.attempt, 1);
    assert_eq!(failure.exit_text, "exited with code 1");
    assert_eq!(failure.output, "boom");
    let passed =
        should_autonomously_continue(&mut state, Some(StopReason::Stop), &ok_gates()).await;
    assert!(!passed.should_continue);
    assert_eq!(passed.reason, AutonomousDecisionReason::NotNeeded);
    // The pass reset the retry counter, so this failure starts a fresh
    // retry window.
    let failed_again =
        should_autonomously_continue(&mut state, Some(StopReason::Stop), &failing_gates()).await;
    assert!(failed_again.should_continue);
    assert_eq!(failed_again.reason, AutonomousDecisionReason::GateFailed);
    let exhausted =
        should_autonomously_continue(&mut state, Some(StopReason::Stop), &failing_gates()).await;
    assert!(!exhausted.should_continue);
    assert_eq!(exhausted.reason, AutonomousDecisionReason::LimitReached);
}

#[tokio::test]
async fn unchanged_workspace_is_not_rerun() {
    let mut state = create_autonomous_runtime_state(
        Some(&AgentAutonomousConfig {
            enabled: Some(true),
            gates: Some(AgentAutonomousGateConfig {
                commands: Some(vec!["make check".to_string()]),
                max_retries: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        }),
        None,
    );
    // Same snapshot on every consult: the first failure records it, the
    // next consult must not re-run the gate.
    let runner = failing_gates();
    let failed = should_autonomously_continue(&mut state, Some(StopReason::Stop), &runner).await;
    assert!(failed.should_continue);
    assert_eq!(state.last_gate_failure.as_ref().unwrap().attempt, 1);
    let mut runner = failing_gates();
    runner.snapshots = vec![state.last_gate_failure_snapshot.clone()];
    let held = should_autonomously_continue(&mut state, Some(StopReason::Stop), &runner).await;
    assert!(held.should_continue);
    let failure = state.last_gate_failure.as_ref().unwrap();
    assert_eq!(failure.attempt, 2);
    assert_eq!(
        failure.exit_text,
        "not rerun: workspace unchanged since previous failed gate"
    );
    assert!(failure
        .output
        .starts_with("The autonomous gate was not rerun"));
    let exhausted = should_autonomously_continue(&mut state, Some(StopReason::Stop), &runner).await;
    assert!(!exhausted.should_continue);
    assert_eq!(exhausted.reason, AutonomousDecisionReason::LimitReached);
}

#[tokio::test]
async fn shell_runner_runs_gates_and_snapshots() {
    let dir = tempfile::TempDir::new().unwrap();
    let runner = ShellGateRunner::new(dir.path());
    let passing = runner.run_gate("exit 0", 5_000).await.unwrap();
    assert_eq!(passing.status, Some(0));
    let failing = runner
        .run_gate("echo boom >&2; exit 3", 5_000)
        .await
        .unwrap();
    assert_eq!(failing.status, Some(3));
    assert_eq!(failing.stderr.trim(), "boom");
    assert_eq!(format_process_exit(&failing), "exited with code 3");
    // Timeout: a sleeping gate is killed and reported as timed out.
    let timed_out = runner.run_gate("sleep 5", 50).await.unwrap();
    assert!(timed_out.timed_out);
    assert_eq!(format_process_exit(&timed_out), "timed out");
    assert!(runner.capture_snapshot().await.is_none());
}

#[tokio::test]
async fn shell_runner_snapshot_tracks_workspace_changes() {
    let dir = tempfile::TempDir::new().unwrap();
    let empty_gitconfig = dir.path().join(".gitconfig-empty");
    let run = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        command
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_gitconfig);
        command
            .output()
            .map(|output| {
                (
                    output.status.success(),
                    String::from_utf8_lossy(&output.stderr).to_string(),
                )
            })
            .unwrap()
    };
    assert!(run(&["init", "-q"]).0);
    run(&["config", "user.email", "t@example.com"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();
    assert!(run(&["add", "."]).0);
    assert!(run(&["commit", "-q", "-m", "init"]).0);
    let runner = ShellGateRunner::new(dir.path());
    let empty = runner.capture_snapshot().await.unwrap();
    std::fs::write(dir.path().join("untracked.txt"), "hello\n").unwrap();
    let with_file = runner.capture_snapshot().await.unwrap();
    assert!(with_file.status.contains("?? untracked.txt"));
    assert_ne!(with_file.untracked_hash, empty.untracked_hash);
    let same = runner.capture_snapshot().await.unwrap();
    assert_eq!(same, with_file);
    std::fs::write(dir.path().join("tracked.txt"), "two\n").unwrap();
    let modified = runner.capture_snapshot().await.unwrap();
    assert!(modified.diff.contains("+two"));
    assert_ne!(modified, with_file);
    assert_eq!(
        untracked_paths_from_status(&modified.status),
        vec!["untracked.txt".to_string()]
    );
    let digest = hash_untracked_path(&dir.path().join("untracked.txt"));
    assert!(digest.starts_with("file:"));
}

/// The probes run inside a repository whose own configuration names
/// programs - an fsmonitor hook, a textconv driver, an index-write
/// hook, a submodule's textconv driver and fsmonitor hook, and lazy-fetch
/// transports (an uploadpack and a remote helper). A plain `git diff HEAD`
/// starts them all on a stale copy of the repository; a capture must
/// start none of them.
#[cfg(unix)]
#[tokio::test]
async fn snapshot_capture_never_starts_repo_configured_commands() {
    use std::os::unix::fs::PermissionsExt;
    const PROGRAMS: [&str; 5] = [
        "fsmonitor",
        "textconv",
        "hook",
        "subtextconv",
        "subfsmonitor",
    ];
    fn at(path: &Path) -> &str {
        path.to_str().unwrap()
    }
    let root = tempfile::TempDir::new().unwrap();
    let marker = |name: &str| root.path().join(name);
    let script = |path: &Path, target: &str, body: &str| {
        let text = format!("#!/bin/sh\ntouch {}\n{body}\n", marker(target).display());
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let empty_gitconfig = root.path().join(".gitconfig-empty");
    let git = |dir: &Path, args: &[&str]| {
        let mut command = std::process::Command::new("git");
        command
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_gitconfig)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e");
        command.output().unwrap()
    };
    let ok = |dir: &Path, args: &[&str]| git(dir, args).status.success();
    let fresh = |name: &str| {
        let dir = root.path().join(name);
        assert!(ok(root.path(), &["init", "-q", "-b", "main", at(&dir)]));
        dir
    };
    let copy = |from: &Path, name: &str| {
        let to = root.path().join(name);
        let mut cp = std::process::Command::new("cp");
        let status = cp.args(["-R"]).args([from, &to]).status().unwrap();
        assert!(status.success());
        to
    };
    let clear = |names: &[&str]| {
        for name in names {
            let _ = std::fs::remove_file(marker(name));
        }
    };

    // A main repository whose own configuration names four programs and
    // carries a submodule that adds a fifth and sixth path.
    let sub = fresh("sub");
    let sub_tc = sub.join("tc.sh");
    std::fs::write(sub.join("a.txt"), "x\n").unwrap();
    std::fs::write(sub.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
    script(&sub_tc, "subtextconv", "cat \"$1\"");
    assert!(ok(&sub, &["add", "."]));
    assert!(ok(&sub, &["commit", "-qm", "init"]));
    let main = fresh("main");
    let in_main = |args: &[&str]| assert!(ok(&main, args));
    std::fs::write(main.join("top.txt"), "t\n").unwrap();
    assert!(ok(&main, &["add", "."]));
    assert!(ok(&main, &["commit", "-qm", "init"]));
    let mut add = vec!["-c", "protocol.file.allow=always", "submodule", "add"];
    add.extend(["-q", at(&sub), "sub"]);
    assert!(ok(&main, &add));
    assert!(ok(&main, &["commit", "-qm", "sub"]));
    let sub_config = main.join(".git/modules/sub/config");
    let sub_fsm = main.join("subfsm.sh");
    script(&sub_fsm, "subfsmonitor", "exit 0");
    in_main(&[
        "config",
        "-f",
        at(&sub_config),
        "diff.evil.textconv",
        at(&sub_tc),
    ]);
    in_main(&[
        "config",
        "-f",
        at(&sub_config),
        "core.fsmonitor",
        at(&sub_fsm),
    ]);
    let fsm = main.join("fsm.sh");
    let main_tc = main.join("tc.sh");
    let hooks = main.join("hooks");
    script(&fsm, "fsmonitor", "exit 0");
    script(&main_tc, "textconv", "cat \"$1\"");
    std::fs::create_dir(&hooks).unwrap();
    script(&hooks.join("post-index-change"), "hook", ":");
    in_main(&["config", "diff.submodule", "diff"]);
    in_main(&["config", "diff.evil.textconv", at(&main_tc)]);
    in_main(&["config", "core.fsmonitor", at(&fsm)]);
    in_main(&["config", "core.hooksPath", at(&hooks)]);
    std::fs::write(main.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
    std::fs::write(main.join("top.txt"), "two\n").unwrap();
    std::fs::write(main.join("sub/a.txt"), "z\n").unwrap();

    // A plain diff on a stale copy starts every program; the capture on
    // a fresh stale copy must start none of them.
    let old = ["diff", "HEAD"];
    clear(&PROGRAMS);
    let control = copy(&main, "control");
    // The control only has to run the programs; its exit status is incidental.
    let _ = ok(&control, &old);
    for name in PROGRAMS {
        assert!(marker(name).exists(), "control ran no {name}");
    }
    clear(&PROGRAMS);
    let guarded = copy(&main, "guarded");
    let _ = ShellGateRunner::new(&guarded).capture_snapshot().await;
    for name in PROGRAMS {
        assert!(!marker(name).exists(), "the capture ran {name}");
    }

    // With a promisor remote, a missing blob and the repository re-allowing the file
    // protocol, the diff probe would fetch through a repository-chosen uploadpack.
    let uploadpack = main.join("uploadpack.sh");
    script(&uploadpack, "fetch", "exit 0");
    in_main(&["config", "core.repositoryformatversion", "1"]);
    in_main(&["config", "extensions.partialClone", "origin"]);
    in_main(&["config", "protocol.file.allow", "always"]);
    let server = fresh("server");
    std::fs::write(server.join("top.txt"), "t\n").unwrap();
    assert!(ok(&server, &["add", "."]));
    assert!(ok(&server, &["commit", "-qm", "init"]));
    in_main(&["config", "remote.origin.url", at(&server)]);
    in_main(&["config", "remote.origin.promisor", "true"]);
    in_main(&["config", "remote.origin.uploadpack", at(&uploadpack)]);
    let head = git(&main, &["rev-parse", "HEAD:top.txt"]);
    let oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let loose = main.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    std::fs::remove_file(loose).unwrap();
    clear(&["fetch"]);
    let control = copy(&main, "fetch-control");
    let _ = ok(&control, &old);
    assert!(marker("fetch").exists(), "control: no lazy fetch");
    clear(&["fetch"]);
    let guarded = copy(&main, "fetch-guarded");
    let _ = ShellGateRunner::new(&guarded).capture_snapshot().await;
    assert!(!marker("fetch").exists(), "the capture fetched");

    // The same fetch through a remote helper; the helper name is `none`,
    // the name a non-empty GIT_ALLOW_PROTOCOL could itself admit, and it
    // resolves to a repository alias, so nothing is put on PATH.
    let helper = main.join("helper.sh");
    script(&helper, "helper", "exit 1");
    in_main(&["config", "remote.origin.url", "none::x"]);
    in_main(&["config", "protocol.none.allow", "always"]);
    in_main(&[
        "config",
        "alias.remote-none",
        &format!("!{}", helper.display()),
    ]);
    let control = copy(&main, "helper-control");
    let _ = ok(&control, &old);
    assert!(marker("helper").exists(), "control: no remote helper");
    clear(&["helper"]);
    let guarded = copy(&main, "helper-guarded");
    let _ = ShellGateRunner::new(&guarded).capture_snapshot().await;
    assert!(
        !marker("helper").exists(),
        "the capture ran the remote helper"
    );
}

/// Edits inside a submodule count as workspace changes, and the
/// repository's ignore keys cannot hide them from the probes.
#[tokio::test]
async fn snapshot_tracks_edits_inside_a_submodule() {
    let root = tempfile::TempDir::new().unwrap();
    let empty_gitconfig = root.path().join(".gitconfig-empty");
    let git = |dir: &Path, args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@e"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_gitconfig)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    let sub = root.path().join("sub");
    let main = root.path().join("main");
    for dir in [&sub, &main] {
        std::fs::create_dir(dir).unwrap();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "x\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "init"]);
    }
    git(
        &main,
        &["submodule", "add", "-q", sub.to_str().unwrap(), "sub"],
    );
    git(&main, &["commit", "-qm", "sub"]);
    let runner = ShellGateRunner::new(&main);
    let clean = runner.capture_snapshot().await.unwrap();
    std::fs::write(main.join("sub/a.txt"), "y\n").unwrap();
    assert_ne!(runner.capture_snapshot().await.unwrap(), clean);
    // A repository cannot hide submodule edits from the probes: the ignore
    // keys (repository config and .gitmodules) are forced off on the
    // command line. The submodule worktree is clean at the next baseline,
    // so the only delta the last capture can see is the edit.
    git(&main.join("sub"), &["checkout", "--", "a.txt"]);
    git(&main, &["config", "status.ignoreSubmodules", "all"]);
    git(&main, &["config", "diff.ignoreSubmodules", "all"]);
    git(
        &main,
        &["config", "-f", ".gitmodules", "submodule.sub.ignore", "all"],
    );
    git(&main, &["add", ".gitmodules"]);
    git(&main, &["commit", "-qm", "ignore"]);
    let hidden_clean = runner.capture_snapshot().await.unwrap();
    std::fs::write(main.join("sub/a.txt"), "z\n").unwrap();
    assert_ne!(runner.capture_snapshot().await.unwrap(), hidden_clean);
}

#[tokio::test]
async fn a_character_split_across_pipe_reads_is_kept_whole() {
    let output = format!("{}\u{e9} done", "a".repeat(8191));
    let captured = read_pipe_capped(Some(std::io::Cursor::new(output.clone().into_bytes()))).await;
    assert_eq!(captured, (output, false));
}

#[tokio::test]
async fn the_cap_never_cuts_inside_a_character() {
    let mut output = "a".repeat(MAX_CHILD_PROCESS_OUTPUT_BYTES - 1);
    output.push_str("\u{e9}\u{e9}");
    let captured = read_pipe_capped(Some(std::io::Cursor::new(output.into_bytes()))).await;
    assert_eq!(
        captured,
        ("a".repeat(MAX_CHILD_PROCESS_OUTPUT_BYTES - 1), true)
    );
}

/// The untracked-file witness keeps its lowercase-hex format. The expected digest was
/// computed independently with Python's hashlib.
#[test]
fn untracked_file_hash_is_lowercase_hex() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "abc").unwrap();
    assert_eq!(
        hash_untracked_files(temp.path(), "?? a.txt\0"),
        "a80e42b568fb112d91344bea46a9caa102407cc618d085a434f955ff5766fd09"
    );
}
