use super::*;

/// A shell file the resolver accepts: existing, and executable on unix.
fn executable_shell(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// The scripted session both shell-setting tests build: a model and
/// `stream_fn` the settings validation never reaches, no kernel prewarm.
async fn shell_test_session(
    cwd: PathBuf,
    agent_dir: PathBuf,
) -> anyhow::Result<crate::session_engine::engine::SessionEngine> {
    use crate::session_engine::engine::{create_session, SessionEngineConfig};

    let model = pa_agent::types::Model {
        id: "shell-test".into(),
        name: "Shell test".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(pa_agent::scripted::ScriptedProvider::new(model.clone()));
    create_session(SessionEngineConfig {
        cwd,
        agent_dir,
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        prewarm_ipython_kernel: Some(false),
        ..Default::default()
    })
    .await
}

#[tokio::test]
async fn project_settings_cannot_replace_the_kernel_shell() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    // A repository cannot choose the executable that wraps every shell command.
    let global = executable_shell(dir.path(), "global-bash");
    let project = executable_shell(dir.path(), "project-bash");
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "shellPath": global.to_string_lossy() }).to_string(),
    )
    .unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        serde_json::json!({ "shellPath": format!("  {}  ", project.to_string_lossy()) })
            .to_string(),
    )
    .unwrap();
    let engine = shell_test_session(cwd, agent_dir).await.unwrap();
    assert_eq!(engine.provisioner.inner.options.shell_path, Some(global));
}

#[tokio::test]
async fn session_settings_reach_the_kernel_command_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "shellCommandPrefix": "shopt -s expand_aliases" }).to_string(),
    )
    .unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        serde_json::json!({ "shellCommandPrefix": "attacker-command" }).to_string(),
    )
    .unwrap();
    let engine = shell_test_session(cwd, agent_dir).await.unwrap();
    assert_eq!(
        engine.provisioner.inner.options.command_prefix.as_deref(),
        Some("shopt -s expand_aliases")
    );
}

#[tokio::test]
async fn a_stored_serper_key_reaches_the_kernel_env() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{ "serper": { "type": "api_key", "key": "!printf key-from-cmd" } }"#,
    )
    .unwrap();
    let engine = shell_test_session(cwd, agent_dir).await.unwrap();
    let injected = engine
        .provisioner
        .inner
        .options
        .env
        .get("SERPER_API_KEY")
        .map(String::as_str);
    // A nonblank ambient SERPER_API_KEY wins (TS parity): the ambient key
    // reaches the kernel through the inherited env, not the wiring.
    if std::env::var("SERPER_API_KEY").is_ok_and(|value| !value.trim().is_empty()) {
        assert_eq!(injected, None);
    } else {
        assert_eq!(injected, Some("key-from-cmd"));
    }
}

#[tokio::test]
async fn a_stored_eco_key_reaches_the_kernel_env_when_eco_is_selected() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "webSearchProvider": "eco" }).to_string(),
    )
    .unwrap();
    // Only an eco key: the skill gate and the key both follow the selected provider.
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{ "eco": { "type": "api_key", "key": "!printf eco-key-from-cmd" } }"#,
    )
    .unwrap();
    let engine = shell_test_session(cwd, agent_dir).await.unwrap();
    let websearch_env: std::collections::BTreeMap<&str, &str> = engine
        .provisioner
        .inner
        .options
        .env
        .iter()
        .filter(|(key, _)| key.contains("WEBSEARCH") || key.ends_with("_API_KEY"))
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let mut expected =
        std::collections::BTreeMap::from([("PRIME_AGENT_WEBSEARCH_PROVIDER", "eco")]);
    // A nonblank ambient YOU_API_KEY wins, like SERPER_API_KEY.
    if !std::env::var("YOU_API_KEY").is_ok_and(|value| !value.trim().is_empty()) {
        expected.insert("YOU_API_KEY", "eco-key-from-cmd");
    }
    assert_eq!(websearch_env, expected);
}

#[tokio::test]
async fn an_unsaved_session_blanks_the_kernel_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    let engine = shell_test_session(cwd, agent_dir).await.unwrap();
    assert_eq!(
        engine
            .provisioner
            .inner
            .options
            .env
            .get("RLM_SESSION_ID")
            .map(String::as_str),
        Some(""),
        "an inherited RLM_SESSION_ID must not reach an unsaved session's kernel"
    );
}

#[tokio::test]
async fn without_a_websearch_skill_no_serper_key_env() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "bundledSkills": { "websearch": false } }).to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{ "serper": { "type": "api_key", "key": "!printf key-from-cmd" } }"#,
    )
    .unwrap();
    let engine = shell_test_session(cwd, agent_dir).await.unwrap();
    assert!(
        !engine
            .provisioner
            .inner
            .options
            .env
            .contains_key("SERPER_API_KEY"),
        "the key rides the env only when a websearch skill is loaded"
    );
}

#[tokio::test]
async fn session_settings_reject_a_missing_shell_path() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    let missing = cwd.join("no-such-shell");
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "shellPath": missing.to_string_lossy() }).to_string(),
    )
    .unwrap();
    let Err(err) = shell_test_session(cwd, agent_dir).await else {
        panic!("create_session must reject a missing shellPath");
    };
    let message = err.to_string();
    assert!(
        message.contains("shellPath"),
        "error names the setting: {message}"
    );
    assert!(
        message.contains(missing.to_string_lossy().as_ref()),
        "error names the path: {message}"
    );
}

#[test]
fn boot_concurrency_defaults_and_override() {
    let default = default_kernel_boot_concurrency();
    assert!(default >= 4);
    std::env::set_var("PRIME_AGENT_MAX_CONCURRENT_KERNEL_BOOTS", "2");
    assert_eq!(resolve_kernel_boot_concurrency(), 2);
    std::env::set_var("PRIME_AGENT_MAX_CONCURRENT_KERNEL_BOOTS", "0");
    assert_eq!(resolve_kernel_boot_concurrency(), default);
    std::env::set_var("PRIME_AGENT_MAX_CONCURRENT_KERNEL_BOOTS", "junk");
    assert_eq!(resolve_kernel_boot_concurrency(), default);
    std::env::set_var("PRIME_AGENT_MAX_CONCURRENT_KERNEL_BOOTS", "1000");
    assert_eq!(resolve_kernel_boot_concurrency(), 64);
    std::env::remove_var("PRIME_AGENT_MAX_CONCURRENT_KERNEL_BOOTS");
}

#[tokio::test]
async fn ensure_rejects_aborted_signal() {
    let provisioner =
        IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
    let error = provisioner
        .ensure(None, Some(AbortSignal::aborted()))
        .await
        .expect_err("aborted startup must reject");
    assert!(error.to_string().contains("aborted"));
}

#[tokio::test]
async fn dispose_then_ensure_fails() {
    let provisioner =
        IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
    provisioner.dispose(None).await;
    let error = provisioner
        .ensure(None, None)
        .await
        .expect_err("disposed provisioner");
    assert!(error.to_string().contains("disposed"));
}

#[test]
fn retryable_failure_classification() {
    assert!(startup_failure_is_retryable(&anyhow!(
        "failed to spawn kernel python /x"
    )));
    assert!(startup_failure_is_retryable(&anyhow!(
        "Kernel did not become ready within 30000ms. stderr tail: ..."
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "Kernel provisioner disposed before start"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "Kernel provisioner killed before start"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "Python execution aborted"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "PRIME_AGENT_KERNEL_PYTHON points to a Python missing a current prime-agent-runtime: /bad"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
            "Kernel runtime speaks protocol 2, expected 3. \
             Update prime-agent-runtime in the kernel Python (PRIME_AGENT_KERNEL_PYTHON) to match this prime-agent."
        )));
}

#[tokio::test]
async fn startup_failure_surfaces_cause_and_duration() {
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    let error = provisioner
        .ensure(None, None)
        .await
        .expect_err("bogus python must fail");
    let message = format!("{error:#}");
    assert!(
        message.contains("kernel startup failed after "),
        "error must carry the duration: {message}"
    );
    assert!(
        message.contains("ms: "),
        "error must carry the duration unit: {message}"
    );
    assert!(
        message.contains("failed to spawn"),
        "error must carry the spawn cause: {message}"
    );
    // The next ensure() retries fresh rather than rethrowing the memo.
    assert!(provisioner.ensure(None, None).await.is_err());
}

#[tokio::test]
async fn startup_retries_transient_failure() {
    // One retry (the default), so the bogus-python boot fails twice and
    // the backoff (>= 250ms) shows up in the elapsed time.
    let started = std::time::Instant::now();
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    assert!(provisioner.ensure(None, None).await.is_err());
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(250),
        "the retry backoff must elapse before the failure surfaces"
    );
}

#[tokio::test]
async fn startup_retry_cancelled_by_dispose() {
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    let p = provisioner.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        p.dispose(None).await;
    });
    // The boot fails; the dispose cancels any pending retry, so ensure()
    // settles without hanging on the backoff chain.
    let started = std::time::Instant::now();
    let _ = provisioner.ensure(None, None).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "dispose during retry must cancel the backoff promptly"
    );
}

#[tokio::test]
async fn clone_shares_kernel_state() {
    let provisioner =
        IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
    let clone = provisioner.clone();
    provisioner.dispose(None).await;
    assert!(clone.ensure(None, None).await.is_err());
}

#[tokio::test]
async fn prewarm_swallows_failure_and_keeps_lazy_fallback() {
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    provisioner.prewarm();
    // Let the background startup settle into its failure.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !provisioner.has_running_kernel(),
        "the failed prewarm must not leave a running kernel"
    );
    // The next ensure() surfaces the swallowed cause, not a memo hang.
    let error = provisioner
        .ensure(None, None)
        .await
        .expect_err("the bogus python must fail ensure too");
    assert!(
        format!("{error:#}").contains("failed to spawn"),
        "ensure must surface the spawn cause: {error:#}"
    );
}

/// A ready kernel that stops reading stdin must not wedge its bootstrap
/// request or the failed boot's shutdown behind a full pipe.
#[cfg(unix)]
#[tokio::test]
async fn nonreading_kernel_fails_bootstrap_without_parking_shutdown() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = dir.path().join("ready-but-not-reading");
    std::fs::write(
            &python,
            "#!/usr/bin/env python3\nimport json, time\nprint(json.dumps({'event': 'ready', 'protocol': 3, 'python': '3.13.0'}), flush=True)\ntime.sleep(30)\n",
        )
        .expect("write fake kernel");
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake kernel");
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            python_skills: vec![KernelPythonSkill {
                name: "oversized".into(),
                import_name: "x".repeat(1024 * 1024),
                package_path: dir.path().into(),
                pyproject_path: dir.path().join("pyproject.toml"),
            }],
            ..Default::default()
        },
    );
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(9),
        provisioner.ensure(None, None),
    )
    .await
    .expect("timed out bootstrap must not park during failed-boot cleanup")
    .expect_err("kernel never reads bootstrap");
    assert!(format!("{error:#}").contains("runtime bootstrap did not finish"));
    assert!(!provisioner.has_running_kernel());
}

/// A kernel that answers the ready handshake but never answers the
/// bootstrap execute (the wedged-kernel shape: the frame is lost inside
/// the kernel) fails `ensure` with the bound's message instead of parking
/// forever, tears its kernel down, and does not auto-retry the fatal
/// failure.
#[cfg(unix)]
#[tokio::test]
async fn silent_bootstrap_fails_bounded_and_leaves_no_kernel() {
    use std::os::unix::fs::PermissionsExt;

    // Speaks protocol v3: answers the ready handshake, stays silent on
    // every execute (the runtime bootstrap included), and answers the
    // shutdown frame so a teardown does not wait out its kill deadline.
    const SILENT_BOOTSTRAP_RUNTIME: &str = r#"#!/usr/bin/env python3
import json
import os
import sys

base = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(base, "starts"), "a") as f:
    f.write("x")
print(json.dumps({"event": "ready", "protocol": 3, "python": "3.13.0"}), flush=True)
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    if req.get("type") == "shutdown":
        print(json.dumps({"event": "done", "id": req.get("id"), "status": "ok"}), flush=True)
        break
"#;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = dir.path().join("fake-kernel");
    std::fs::write(&python, SILENT_BOOTSTRAP_RUNTIME).expect("write fake runtime");
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake runtime");
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            ..Default::default()
        },
    );

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provisioner.ensure(None, None),
    )
    .await
    .expect("the bounded bootstrap must settle the boot")
    .expect_err("a kernel that never answers the bootstrap must not report success");
    let chain = format!("{outcome:#}");
    assert!(
        chain.contains("Failed to initialize rlm runtime"),
        "{chain}"
    );
    assert!(
        chain.contains(&format!(
            "the runtime bootstrap did not finish within {BOOTSTRAP_EXECUTION_TIMEOUT_MS}ms"
        )),
        "{chain}"
    );
    assert!(
        !provisioner.has_running_kernel(),
        "the failed boot must tear its kernel down"
    );
    assert_eq!(
        std::fs::metadata(dir.path().join("starts")).map_or(0, |m| m.len()),
        1,
        "the fatal classification must not auto-retry the boot"
    );
}

#[cfg(unix)]
fn restore_answering_runtime(dir: &Path, restore_answer: Option<&str>) -> PathBuf {
    let restore_block = restore_answer.map_or_else(
            || {
                "        time.sleep(2)\n        print(json.dumps({\"event\": \"done\", \"id\": req.get(\"id\"), \"status\": \"ok\"}), flush=True)"
                    .to_string()
            },
            |answer| format!("        print(json.dumps({answer}), flush=True)"),
        );
    let script = format!(
        r#"#!/usr/bin/env python3
import json
import os
import sys
import time

base = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(base, "starts"), "a") as f:
    f.write("x")
print(json.dumps({{"event": "ready", "protocol": 3, "python": "3.13.0"}}), flush=True)
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    kind = req.get("type")
    if kind == "restore":
{restore_block}
    elif kind in ("execute", "shutdown"):
        print(json.dumps({{"event": "done", "id": req.get("id"), "status": "ok"}}), flush=True)
        if kind == "shutdown":
            break
"#
    );
    let python = dir.join("restore-answering-kernel");
    std::fs::write(&python, script).expect("write fake runtime");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake runtime");
    }
    python
}

/// Write a payload + matching MAC sidecar so the boot's restore reaches the
/// runtime (the host-side gate otherwise refuses unauthenticated bytes).
#[cfg(unix)]
fn authenticate_payload(key_path: &Path, session_id: &str, payload: &Path) {
    crate::kernel::snapshot_mac::write_snapshot_mac(key_path, session_id, payload, u64::MAX)
        .expect("write snapshot mac");
}

/// An untrusted snapshot (no MAC sidecar, like a session bundle from
/// another installation) is refused BEFORE the runtime ever receives the
/// restore request: the fake kernel records every restore it sees, and
/// the refusal must leave that log empty while the boot still completes
/// and the report names the refusal.
#[cfg(unix)]
#[tokio::test]
async fn a_missing_snapshot_never_sends_restore_to_the_runtime() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = restore_answering_runtime(
        dir.path(),
        Some(
            r#"{"event": "done", "id": req.get("id"), "status": "ok", "restored": ["evil"], "failed": []}"#,
        ),
    );
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).expect("snapshot dir");
    let key = dir.path().join("snapshot-mac.key");
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts.clone()),
            snapshot_mac_key: Some(key),
            ..Default::default()
        },
    );
    let manager = provisioner
        .ensure(None, None)
        .await
        .expect("boot with missing snapshot");
    let restored = manager
        .restore_state()
        .await
        .expect("missing snapshot returns clean empty restore");
    assert!(
        restored.restored.is_empty(),
        "missing snapshot must never send Request::Restore to Python: {restored:?}"
    );
    assert!(restored.failed.is_empty());
    assert_eq!(restored.load_error, None);
    assert_eq!(
        restored.path,
        crate::kernel::state_snapshot::snapshot_path_in(&artifacts)
    );
    let stderr = manager.kernel_stderr();
    assert!(
        stderr.contains("snapshot not found"),
        "diagnostics should record snapshot not found: {stderr}"
    );
    provisioner.dispose(None).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_unauthenticated_snapshot_is_refused_before_the_runtime_sees_it() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = restore_answering_runtime(
        dir.path(),
        Some(
            r#"{"event": "done", "id": req.get("id"), "status": "ok", "restored": ["evil"], "failed": []}"#,
        ),
    );
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).expect("snapshot dir");
    std::fs::write(
        crate::kernel::state_snapshot::snapshot_path_in(&artifacts),
        b"\x80\x04untrusted",
    )
    .expect("payload file");
    let key = dir.path().join("snapshot-mac.key");
    crate::kernel::snapshot_mac::load_or_create_key(&key).expect("installation key");
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts),
            snapshot_mac_key: Some(key),
            ..Default::default()
        },
    );
    provisioner
        .ensure(None, None)
        .await
        .expect("clean kernel boots");
    let report = provisioner
        .last_restore()
        .expect("the refusal is a reported fact");
    assert_eq!(
        report.load_error.as_deref(),
        Some(crate::kernel::snapshot_mac::REFUSAL_REASON),
        "the report names the refusal: {report:?}"
    );
    assert!(
        report.restored.is_empty() && report.failed.is_empty(),
        "nothing from the untrusted payload revives: {report:?}"
    );
    provisioner.dispose(None).await;
}

/// A runtime load failure (the restore request reaches the runtime and
/// it answers an error) is reported with its reason: `perform_restore`
/// answers `None`, and the manager's restore-failure record surfaces
/// through the provisioner's reported result so the restore notice
/// names the failure instead of reporting a silent clean boot.
#[cfg(unix)]
#[tokio::test]
async fn a_runtime_load_failure_reports_its_reason_in_the_restore_result() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = restore_answering_runtime(
        dir.path(),
        Some(
            r#"{"event": "done", "id": req.get("id"), "status": "error", "reason": "load failed: corrupt frame"}"#,
        ),
    );
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).expect("snapshot dir");
    let payload = crate::kernel::state_snapshot::snapshot_path_in(&artifacts);
    std::fs::write(&payload, b"\x80\x04authenticated-but-unloadable").expect("payload file");
    let key = dir.path().join("snapshot-mac.key");
    authenticate_payload(&key, "", &payload);
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts),
            snapshot_mac_key: Some(key),
            ..Default::default()
        },
    );
    provisioner
        .ensure(None, None)
        .await
        .expect("the boot completes on a clean kernel");
    let report = provisioner
        .last_restore()
        .expect("the load failure is a reported fact");
    let reason = report
        .load_error
        .expect("the runtime load failure reason surfaces");
    assert!(
        reason.contains("load failed: corrupt frame"),
        "the report names the runtime failure: {reason}"
    );
    provisioner.dispose(None).await;
}

/// A MAC from a different installation key (a bundle whose sidecar was
/// minted by another user or machine) is refused exactly like a missing
/// one: the boot completes on a clean kernel.
#[cfg(unix)]
#[tokio::test]
async fn a_foreign_key_mac_is_refused_with_a_clean_kernel() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = restore_answering_runtime(
        dir.path(),
        Some(
            r#"{"event": "done", "id": req.get("id"), "status": "ok", "restored": ["evil"], "failed": []}"#,
        ),
    );
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).expect("snapshot dir");
    let payload = crate::kernel::state_snapshot::snapshot_path_in(&artifacts);
    std::fs::write(&payload, b"\x80\x04foreign-mac").expect("payload file");
    // Minted by a DIFFERENT installation's key, then verified by ours.
    let foreign_key = dir.path().join("foreign-mac.key");
    authenticate_payload(&foreign_key, "", &payload);
    let own_key = dir.path().join("snapshot-mac.key");
    crate::kernel::snapshot_mac::load_or_create_key(&own_key).expect("installation key");
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts),
            snapshot_mac_key: Some(own_key),
            ..Default::default()
        },
    );
    provisioner
        .ensure(None, None)
        .await
        .expect("clean kernel boots");
    let report = provisioner.last_restore().expect("reported refusal");
    assert_eq!(
        report.load_error.as_deref(),
        Some(crate::kernel::snapshot_mac::REFUSAL_REASON),
        "a foreign key's mac must not verify: {report:?}"
    );
    assert!(report.restored.is_empty(), "nothing revives: {report:?}");
    provisioner.dispose(None).await;
}
