//! Supervisor-side parent-death cleanup for RLM children: TS hosts them in the
//! parent's process (they die with it, even SIGKILL); the Rust redesign hosts each
//! child as its own worker, so the worker-death monitor closes them instead — a plain
//! kill (spawn edge and passive row survive; grandchildren ride the child's handler).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::backpressure::RouteAdmission;
use crate::registry::ResidentWorker;
use crate::supervisor::{Supervisor, ROUTE_TIMEOUT_MS};
use pa_types::daemon::DaemonWorkerDescriptor;

/// Retries for a child that could not be closed at death time (the kill route can
/// arrive before the worker's socket exists).
const CHILD_CLOSE_RETRY_ATTEMPTS: u32 = 3;
/// Space between the close retries: long enough for a starting child to
/// finish connecting, short enough to bound the orphan window.
const CHILD_CLOSE_RETRY_DELAY_MS: u64 = 5_000;

impl Supervisor {
    /// Close the resident RLM children of a worker that died without a teardown,
    /// before the crash recovery, so a relaunched parent never resumes beside an
    /// orphaned child. Best-effort: the close never blocks the restart.
    pub(crate) async fn close_children_of_dead_parent(
        self: &Arc<Self>,
        parent: &Arc<ResidentWorker>,
    ) {
        let children = self.resident_children_of(parent).await;
        if children.is_empty() {
            return;
        }
        self.log_line(&format!(
            "session worker {} died with {} resident RLM child(ren); closing them with the parent",
            parent.worker_id,
            children.len()
        ));
        let mut closed = 0usize;
        let mut unclosed: Vec<Arc<ResidentWorker>> = Vec::new();
        for child in children {
            let child_descriptor = child.descriptor.lock().await.clone();
            self.notify_parent_of_child_termination(
                &child_descriptor,
                "failed",
                "Closed because parent worker exited unexpectedly".to_string(),
                false,
            )
            .await;
            if self.close_dead_child(&child).await {
                closed += 1;
            } else {
                unclosed.push(child);
            }
        }
        self.note_children_closed(closed);
        if !unclosed.is_empty() {
            let supervisor = Arc::clone(self);
            tokio::spawn(async move {
                supervisor.retry_close_children(unclosed).await;
            });
        }
    }

    /// Bounded retries for children the death close could not reach: never a fresh
    /// registry join (the respawned parent shares the dead worker's id, so a re-join
    /// could catch its legitimate children).
    async fn retry_close_children(self: Arc<Self>, children: Vec<Arc<ResidentWorker>>) {
        let mut unclosed = children;
        for _ in 0..CHILD_CLOSE_RETRY_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(CHILD_CLOSE_RETRY_DELAY_MS)).await;
            if self.is_shutting_down() {
                return;
            }
            let mut still_open = Vec::new();
            let mut closed = 0usize;
            for child in unclosed {
                if self.close_dead_child(&child).await {
                    closed += 1;
                } else {
                    still_open.push(child);
                }
            }
            self.note_children_closed(closed);
            unclosed = still_open;
            if unclosed.is_empty() {
                return;
            }
        }
        for child in &unclosed {
            self.log_line(&format!(
                "RLM child worker {} outlived its dead parent and could not be closed",
                child.worker_id
            ));
        }
    }

    /// Close one child of a dead parent: the same plain-kill route the worker-side
    /// close drives, plus the supervisor-side completion: registry + roster drop,
    /// ledger reseed (the passive row appears). The child keeps its resume entry - no
    /// job cancel, no `archived` state - exactly like TS. `false` means still resident.
    async fn close_dead_child(self: &Arc<Self>, child: &Arc<ResidentWorker>) -> bool {
        match self
            .route_command_typed(
                child,
                "kill",
                json!({ "rlmCloseReason": "shutdown" }),
                ROUTE_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await
        {
            Ok(response) if response.success => {
                // The kill is already routed, so the child dies regardless of the
                // tombstone's durability: the exit must read as intentional BEFORE the
                // cleanup, or a failed tombstone persist would look like a crash — the
                // monitor would relaunch the orphan.
                child.transition(crate::registry::WorkerTransition::RequestStop);
                if let Err(error) = self.stop_worker(child).await {
                    self.log_line(&format!(
                        "parent-death stop of RLM child worker {} failed: {error:#}; the routed kill owns the rest",
                        child.worker_id
                    ));
                }
                true
            }
            Ok(response) => {
                self.log_line(&format!(
                    "parent-death close of RLM child worker {} failed: {}",
                    child.worker_id,
                    response
                        .error
                        .unwrap_or_else(|| "worker refused the close".to_string())
                ));
                false
            }
            Err(error) => {
                self.log_line(&format!(
                    "parent-death close of RLM child worker {} failed: {error:#}",
                    child.worker_id
                ));
                false
            }
        }
    }

    /// The resident workers whose durable create names the dead worker as their RLM
    /// parent. The join is the metadata's `parentActiveSessionId` alone: a resumed or
    /// forked copy of the parent's session must never adopt another worker's children.
    pub(crate) async fn notify_parent_of_child_termination(
        self: &Arc<Self>,
        child_descriptor: &DaemonWorkerDescriptor,
        kind: &'static str,
        reason: String,
        parent_is_alive: bool,
    ) {
        let Some(info) = child_termination_target(child_descriptor) else {
            return;
        };
        let parent = if parent_is_alive {
            self.registry
                .resolve(&info.parent_active_session_id)
                .await
                .ok()
        } else {
            None
        };
        if let Some(parent) = parent {
            let supervisor = Arc::clone(self);
            let child_dir = info.child_session_dir.clone();
            let child_id = info.child_id.clone();
            let reason_disk = reason.clone();
            let payload = json!({
                "childId": info.child_id,
                "activeSessionId": info.child_active_session_id,
                "sessionName": info.session_name,
                "kind": kind,
                "reason": reason,
            });
            tokio::spawn(async move {
                let handled = supervisor
                    .route_command_typed(
                        &parent,
                        "worker_child_terminated",
                        payload,
                        ROUTE_TIMEOUT_MS,
                        RouteAdmission::SupervisorInternal,
                    )
                    .await
                    .is_ok_and(|response| {
                        response.success
                            && response
                                .data
                                .as_ref()
                                .and_then(|data| data.get("handled"))
                                .and_then(Value::as_bool)
                                == Some(true)
                    });
                if !handled {
                    if let Some(child_dir) = child_dir {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = crate::rlm_ledger::record_rlm_subagent_display_error(
                                std::path::Path::new(&child_dir),
                                &child_id,
                                &reason_disk,
                                Some(kind),
                            );
                        })
                        .await;
                    }
                }
            });
            return;
        }
        if let Some(child_dir) = info.child_session_dir {
            let child_id = info.child_id;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = crate::rlm_ledger::record_rlm_subagent_display_error(
                    std::path::Path::new(&child_dir),
                    &child_id,
                    &reason,
                    Some(kind),
                );
            })
            .await;
        }
    }

    async fn resident_children_of(&self, parent: &Arc<ResidentWorker>) -> Vec<Arc<ResidentWorker>> {
        let parent_id = {
            let descriptor = parent.descriptor.lock().await;
            descriptor.root_active_session_id.clone()
        };
        let mut children = Vec::new();
        for resident in self.registry.list().await {
            if resident.worker_id == parent.worker_id {
                continue;
            }
            let descriptor = resident.descriptor.lock().await;
            if child_names_parent(&descriptor, &parent_id) {
                drop(descriptor);
                children.push(resident);
            }
        }
        children
    }
}

/// Whether one resident's durable create names `parent_id` as its RLM parent. Top-level
/// and depth-0 roots never match.
struct ChildTerminationTarget {
    parent_active_session_id: String,
    child_id: String,
    child_active_session_id: String,
    session_name: String,
    child_session_dir: Option<String>,
}

fn child_termination_target(descriptor: &DaemonWorkerDescriptor) -> Option<ChildTerminationTarget> {
    let rest = &descriptor.create_command.rest;
    let meta = rest.get("runtimeMetadata")?;
    let parent_active_session_id = meta
        .get("parentActiveSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_string();
    let child_id = rest
        .get("rlmChildId")
        .or_else(|| meta.get("rlmChildId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_string();
    let session_name = rest
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(&child_id)
        .to_string();
    let child_session_dir = descriptor
        .create_command
        .session_path
        .as_deref()
        .and_then(|path| std::path::Path::new(path).parent())
        .map(|dir| dir.to_string_lossy().into_owned());
    Some(ChildTerminationTarget {
        parent_active_session_id,
        child_id,
        child_active_session_id: descriptor.root_active_session_id.clone(),
        session_name,
        child_session_dir,
    })
}

fn child_names_parent(descriptor: &DaemonWorkerDescriptor, parent_id: &str) -> bool {
    descriptor
        .create_command
        .rest
        .get("runtimeMetadata")
        .and_then(|metadata| metadata.get("parentActiveSessionId"))
        .and_then(Value::as_str)
        .is_some_and(|candidate| candidate == parent_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One durable descriptor from a JSON literal (the same fields the
    /// supervisor persists at launch).
    fn descriptor(runtime_metadata: Option<Value>) -> DaemonWorkerDescriptor {
        // The durable create command flattens its `rest` map, so the runtime metadata
        // sits directly under `createCommand`.
        let mut create_command = json!({
            "sessionPath": "/tmp/child.jsonl",
            "noSession": false,
            "cwd": "/work",
        });
        if let Some(metadata) = runtime_metadata {
            create_command["runtimeMetadata"] = metadata;
        }
        serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-child",
            "pid": 42,
            "socketPath": "/tmp/w.sock",
            "recoveryJournalPath": "/tmp/w.recovery.jsonl",
            "supervisorSocketPath": "/tmp/s.sock",
            "authenticationToken": "token",
            "rootActiveSessionId": "child-root",
            "createdAt": "t",
            "updatedAt": "t",
            "lifecycle": "starting",
            "consecutiveFailures": 0,
            "createCommand": create_command,
        }))
        .expect("descriptor json")
    }

    #[test]
    fn a_subagent_names_its_parent_by_active_session_id() {
        let metadata = json!({
            "kind": "subagent",
            "rlmChildId": "sub-1",
            "parentActiveSessionId": "parent-root",
            "rlmDepth": 1,
        });
        let child = descriptor(Some(metadata));
        assert!(child_names_parent(&child, "parent-root"));
        assert!(!child_names_parent(&child, "another-root"));
    }

    #[test]
    fn a_top_level_session_never_matches_a_parent() {
        // No runtime metadata: a plain top-level session create.
        assert!(!child_names_parent(&descriptor(None), "parent-root"));
        // A depth-0 `rlm.create_session` root carries metadata with no
        // parent link.
        let root = descriptor(Some(json!({ "kind": "root" })));
        assert!(!child_names_parent(&root, "parent-root"));
    }

    #[tokio::test]
    async fn notify_parent_of_child_termination_persists_error_and_reseed_delivers_notice_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        let child_dir = dir.path().join("child-session");
        std::fs::create_dir_all(&child_dir).expect("child dir");
        let child_file = child_dir.join("child.jsonl");
        let display = crate::rlm_ledger::RlmSubagentDisplayEntry {
            type_tag: "rlm_subagent".to_string(),
            child_id: "sub-crash-1".to_string(),
            session_name: "worker-crash".to_string(),
            session_dir: child_dir.to_string_lossy().into_owned(),
            session_file: child_file.to_string_lossy().into_owned(),
            rlm_parent_node_id: None,
            prompt: Some("work".to_string()),
            spawn_code: None,
            model: None,
            status: "running".to_string(),
            created_at: 1,
            error: None,
            pending_parent_notice: false,
            pending_parent_notice_kind: None,
        };
        crate::rlm_ledger::write_rlm_subagent_display(&display).expect("write display");

        let supervisor = Arc::new(
            Supervisor::new(crate::supervisor::SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir,
            })
            .expect("supervisor"),
        );

        let mut child_desc = descriptor(Some(json!({
            "parentActiveSessionId": "parent-root",
            "rlmChildId": "sub-crash-1",
        })));
        child_desc.create_command.session_path = Some(child_file.to_string_lossy().into_owned());
        child_desc
            .create_command
            .rest
            .insert("rlmChildId".to_string(), json!("sub-crash-1"));
        child_desc
            .create_command
            .rest
            .insert("name".to_string(), json!("worker-crash"));

        supervisor
            .notify_parent_of_child_termination(
                &child_desc,
                "failed",
                "Closed because parent worker exited unexpectedly".to_string(),
                false,
            )
            .await;
        let saved =
            crate::rlm_ledger::read_rlm_subagent_display(&child_dir).expect("read updated display");
        assert_eq!(saved.status, "error");
        assert_eq!(
            saved.error.as_deref(),
            Some("Closed because parent worker exited unexpectedly")
        );
        assert!(saved.pending_parent_notice);

        assert!(crate::rlm_ledger::clear_rlm_subagent_pending_parent_notice(
            &child_dir,
            "sub-crash-1"
        )
        .expect("clear pending"));
        let after_clear =
            crate::rlm_ledger::read_rlm_subagent_display(&child_dir).expect("read cleared display");
        assert_eq!(after_clear.status, "error");
        assert_eq!(
            after_clear.error.as_deref(),
            Some("Closed because parent worker exited unexpectedly")
        );
        assert!(!after_clear.pending_parent_notice);
        assert!(
            !crate::rlm_ledger::clear_rlm_subagent_pending_parent_notice(&child_dir, "sub-crash-1")
                .expect("second clear is no-op")
        );

        // Error entries cannot be overwritten by stale completed writes.
        let mut stale_completed = after_clear;
        stale_completed.status = "completed".to_string();
        stale_completed.error = None;
        assert!(
            !crate::rlm_ledger::write_rlm_subagent_display(&stale_completed)
                .expect("stale completed rejected over error")
        );

        // Completed children must never be overwritten as failures.
        let completed_dir = dir.path().join("completed-child");
        std::fs::create_dir_all(&completed_dir).expect("completed dir");
        let completed_entry = crate::rlm_ledger::RlmSubagentDisplayEntry {
            type_tag: "rlm_subagent".to_string(),
            child_id: "sub-done-1".to_string(),
            session_name: "worker-done".to_string(),
            session_dir: completed_dir.to_string_lossy().into_owned(),
            session_file: completed_dir
                .join("child.jsonl")
                .to_string_lossy()
                .into_owned(),
            rlm_parent_node_id: None,
            prompt: Some("work".to_string()),
            spawn_code: None,
            model: None,
            status: "completed".to_string(),
            created_at: 2,
            error: None,
            pending_parent_notice: false,
            pending_parent_notice_kind: None,
        };
        assert!(
            crate::rlm_ledger::write_rlm_subagent_display(&completed_entry)
                .expect("write completed")
        );
        assert!(!crate::rlm_ledger::record_rlm_subagent_display_error(
            &completed_dir,
            "sub-done-1",
            "Child worker stopped externally",
            Some("exited"),
        )
        .expect("completed guard"));
        let kept = crate::rlm_ledger::read_rlm_subagent_display(&completed_dir).expect("read kept");
        assert_eq!(kept.status, "completed");
        assert!(kept.error.is_none());
        assert!(!kept.pending_parent_notice);
    }
}
