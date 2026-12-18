//! Integration tests for opt-in `worktree: true` on `SupervisorChildSessions::spawn`.

use super::*;
use crate::protocol::{response_failure, response_success};
use pa_core::session_engine::rlm_host::RlmSpawnKind;
use pa_types::platform::transport::bind_transport;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join("crates/sub")).unwrap();
    std::fs::write(repo.join("crates/sub/lib.rs"), "pub fn ok() {}\n").unwrap();
    run_git(&repo, &["init"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test User"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    repo
}

async fn mock_supervisor(
    keep_dir: tempfile::TempDir,
    socket: PathBuf,
    seen_tx: mpsc::UnboundedSender<Value>,
    fail_create: Arc<AtomicBool>,
) {
    let listener = bind_transport(&socket).await.unwrap();
    let seq = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        let _dir = keep_dir;
        loop {
            let Ok(stream) = listener.accept().await else {
                return;
            };
            let seen_tx = seen_tx.clone();
            let fail_create = Arc::clone(&fail_create);
            let seq = Arc::clone(&seq);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.split();
                let mut reader = BufReader::new(reader);
                writer
                    .write_all(
                        br#"{"type":"daemon_hello","protocol":{"name":"prime-agent.daemon","version":7}}
"#,
                    )
                    .await
                    .unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        return;
                    }
                    let value: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = value["id"].as_str().unwrap_or_default().to_string();
                    let command = value["command"].clone();
                    let command_type = command["type"].as_str().unwrap_or_default();
                    let response = match command_type {
                        "create" => {
                            let _ = seen_tx.send(command.clone());
                            if fail_create.load(Ordering::SeqCst) {
                                response_failure(
                                    Some(&id),
                                    command_type,
                                    "simulated create failure",
                                    None,
                                )
                            } else {
                                let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                                let session_name = command["name"].as_str().unwrap_or_default();
                                response_success(
                                    Some(&id),
                                    command_type,
                                    Some(json!({
                                        "activeSessionId": format!("child-live-{n}"),
                                        "sessionId": format!("child-file-{n}"),
                                        "sessionFile": format!("/tmp/child-{n}.jsonl"),
                                        "sessionName": session_name,
                                    })),
                                )
                            }
                        }
                        "prompt" | "wait_for_idle" | "kill" => {
                            response_success(Some(&id), command_type, None)
                        }
                        "list" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({ "sessions": [] })),
                        ),
                        "get_state" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({
                                "isStreaming": false,
                                "sessionActions": { "queuedCount": 0 },
                            })),
                        ),
                        other => response_failure(Some(&id), other, "unexpected command", None),
                    };
                    let mut out = serde_json::to_string(&response).unwrap();
                    out.push('\n');
                    if writer.write_all(out.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

fn spawn_req(name: &str, cwd: Option<String>, worktree: bool) -> RlmSpawnRequest {
    RlmSpawnRequest {
        prompt: "edit in worktree".to_string(),
        name: Some(name.to_string()),
        model: None,
        thinking: None,
        subagent_effort: None,
        cwd,
        worktree,
        kind: RlmSpawnKind::Subagent,
        spawned_by_request_id: None,
        factory: None,
    }
}

async fn make_sessions(
    agent_dir: &Path,
    parent_cwd: &Path,
    seen_tx: mpsc::UnboundedSender<Value>,
    fail_create: Arc<AtomicBool>,
) -> SupervisorChildSessions {
    let dir = crate::test_support::restricted_temp_dir();
    let socket = dir.path().join("rlm-worktree.sock");
    mock_supervisor(dir, socket.clone(), seen_tx, fail_create).await;
    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(socket));
    let sessions = SupervisorChildSessions::new(
        link,
        agent_dir.to_path_buf(),
        "parent-live".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            agent_dir.to_path_buf(),
            true,
        )),
        String::new(),
    );
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(parent_cwd.to_string_lossy().into_owned()),
        ..ParentIdentity::with_default_depth()
    });
    sessions
}

#[tokio::test]
async fn worktree_spawn_provisions_exposes_handle_and_cleans_up_on_delete_and_failure() {
    let tmp = tempfile::TempDir::new().unwrap();
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let repo = init_repo(tmp.path());
    let subdir = repo.join("crates/sub");
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let fail_create = Arc::new(AtomicBool::new(false));
    let sessions = make_sessions(&agent_dir, &subdir, seen_tx, Arc::clone(&fail_create)).await;

    let handle = sessions
        .spawn(spawn_req("wt-worker", None, true))
        .await
        .expect("worktree spawn succeeds");
    let wt_root = PathBuf::from(
        handle
            .worktree
            .as_deref()
            .expect("handle.worktree populated"),
    );
    assert_eq!(wt_root, PathBuf::from(&handle.session_dir).join("worktree"));
    assert!(wt_root.is_dir());

    let created_cmd = seen_rx.recv().await.expect("create command recorded");
    assert_eq!(
        created_cmd["config"]["cwd"].as_str(),
        Some(wt_root.join("crates/sub").to_string_lossy().as_ref())
    );
    let listed = sessions.list_subagents().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].worktree.as_deref(), handle.worktree.as_deref());

    let handle2 = sessions
        .spawn(spawn_req("wt-worker-2", None, true))
        .await
        .expect("second worktree spawn succeeds");
    let wt_root2 = PathBuf::from(handle2.worktree.as_deref().expect("second handle.worktree"));
    assert_ne!(wt_root, wt_root2);
    assert!(wt_root2.is_dir());
    let _ = seen_rx.recv().await.unwrap();

    sessions
        .delete_subagent("wt-worker".to_string())
        .await
        .unwrap();
    assert!(
        !wt_root.exists(),
        "delete_subagent must remove the child worktree"
    );
    assert!(wt_root2.is_dir(), "other child worktree stays intact");
    let nested_dir = agent_dir.join("session-artifacts/child-file-2/sub-nested");
    let nested_wt =
        pa_core::session_engine::rlm_worktree::provision_child_worktree(&repo, &nested_dir)
            .expect("provision nested descendant worktree");
    assert!(nested_wt.worktree_root.is_dir());
    {
        let children = sessions.inner.children.lock().await.clone();
        for rec in children {
            let mut g = rec.lock().await;
            if g.rlm_child_id == handle2.rlm_child_id {
                g.run.apply(super::run_state::RunEvent::PromptAdmitted);
                g.run.apply(super::run_state::RunEvent::IdleRead {
                    final_turn_error: None,
                });
            }
        }
    }
    assert_eq!(
        sessions
            .delete_inactive_subagent(&handle2.rlm_child_id)
            .await
            .unwrap(),
        "deleted"
    );
    assert!(
        !wt_root2.exists(),
        "delete_inactive_subagent must remove child worktree"
    );
    assert!(
        !nested_wt.worktree_root.exists(),
        "delete_inactive_subagent must remove nested descendant worktrees"
    );

    fail_create.store(true, Ordering::SeqCst);
    let err = sessions
        .spawn(spawn_req("wt-fail", None, true))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("simulated create failure"),
        "expected simulated create failure in error chain, got: {err:#}"
    );
    let failed_cmd = seen_rx.recv().await.unwrap();
    let failed_wt = PathBuf::from(failed_cmd["runtimeMetadata"]["worktree"].as_str().unwrap());
    assert!(
        !failed_wt.exists(),
        "failed spawn must roll back its provisioned worktree"
    );
    let wt_list = run_git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!wt_list.contains(&failed_wt.to_string_lossy().to_string()));

    let non_git = tmp.path().join("not-a-repo");
    std::fs::create_dir_all(&non_git).unwrap();
    fail_create.store(false, Ordering::SeqCst);
    let err = sessions
        .spawn(spawn_req(
            "wt-nongit",
            Some(non_git.to_string_lossy().into_owned()),
            true,
        ))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not inside a git worktree"));
    assert!(
        seen_rx.try_recv().is_err(),
        "non-git cwd must fail before sending create"
    );
}
