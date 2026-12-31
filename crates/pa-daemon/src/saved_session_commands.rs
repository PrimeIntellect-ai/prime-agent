//! The saved-session catalog and peer-roster surface: the supervisor arms
//! for `rename_saved_session`, `delete_saved_session`, and
//! `list_agent_peers`; the worker arms the selector forms forward to.

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use pa_types::daemon::DaemonCommand;

use crate::lease::canonical_session_path;
use crate::protocol::{response_failure, response_line, response_success, DaemonResponse};
use crate::session_store::{read_session_info, SessionFile};
use crate::summary::{summary_bool, summary_str, summary_u64};
use crate::supervisor::Supervisor;
use crate::worker::Worker;

pub(crate) fn name_unavailable_error(name: &str, depth: u32) -> String {
    format!(
        "Agent name \"{name}\" is unavailable: an agent of that name already exists at depth {depth} under this parent"
    )
}

/// The reservation key: the JSON-encoded `[depth, parentType, parentValue, name]` tuple - the
/// parent keyed by its path, its persisted id, or the root scope.
pub(crate) fn reservation_key(scope: &NameScope) -> String {
    let (parent_type, parent_value) = match (
        scope.depth,
        scope.parent_session_path.as_deref(),
        scope.parent_session_id.as_deref(),
    ) {
        (0, _, _) | (_, None, None) => ("root".to_string(), String::new()),
        (_, Some(path), _) => (
            "path".to_string(),
            canonical_session_path(Path::new(path))
                .to_string_lossy()
                .to_string(),
        ),
        (_, None, Some(id)) => ("id".to_string(), id.to_string()),
    };
    json!([scope.depth, parent_type, parent_value, scope.name]).to_string()
}

/// The name scope a rename target carries into the availability check;
/// spawn admissions reserve under the same `[depth, parent, name]` key.
pub(crate) struct NameScope {
    /// The renamed session's own id (the availability check ignores it).
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) depth: u32,
    pub(crate) parent_session_id: Option<String>,
    pub(crate) parent_session_path: Option<String>,
}

impl NameScope {
    /// Project a roster summary with the explicit requested rename name.
    pub(crate) fn from_summary(summary: &Value, name: String) -> Self {
        Self {
            id: summary_str(summary, "sessionId").to_string(),
            name,
            depth: summary_u64(summary, "rlmDepth") as u32,
            parent_session_id: summary
                .get("parentSessionId")
                .and_then(Value::as_str)
                .map(str::to_string),
            parent_session_path: summary
                .get("parentSessionPath")
                .and_then(Value::as_str)
                .map(str::to_string),
        }
    }

    /// Project a live worker descriptor onto its existing non-empty name scope.
    pub(crate) fn from_descriptor(
        descriptor: &pa_types::daemon::DaemonWorkerDescriptor,
    ) -> Option<Self> {
        let rest = &descriptor.create_command.rest;
        let name = rest
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())?
            .to_string();
        let meta = rest.get("runtimeMetadata").and_then(Value::as_object);
        let depth = rest
            .get("rlmDepth")
            .or_else(|| meta.and_then(|meta| meta.get("rlmDepth")))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let parent_session_id = meta
            .and_then(|meta| meta.get("parentSessionId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let parent_session_path = rest
            .get("parentSessionPath")
            .or_else(|| meta.and_then(|meta| meta.get("parentSessionFile")))
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(str::to_string);
        Some(Self {
            id: descriptor.root_session_id.clone().unwrap_or_default(),
            name,
            depth,
            parent_session_id,
            parent_session_path,
        })
    }
}

fn same_canonical_session_path(left: &Path, right: &Path) -> bool {
    canonical_session_path(left) == canonical_session_path(right)
}

/// One family-catalog row (TS `AgentFamilyCatalogEntry`): the fields the
/// name-availability assertion reads.
struct FamilyRow {
    id: String,
    name: Option<String>,
    depth: u32,
    parent_session_path: Option<String>,
}

/// Depth-0 rows share one scope; deeper rows must share the parent path.
fn same_name_parent(left: &FamilyRow, right: &NameScope) -> bool {
    if left.depth == 0 && right.depth == 0 {
        return true;
    }
    if left.depth != right.depth {
        return false;
    }
    left.parent_session_path.is_some() && left.parent_session_path == right.parent_session_path
}

/// Rename a saved session file by appending one durable `session_info` row.
/// The runtime lease is taken first: a file a live worker owns refuses the
/// rename instead of racing the owner's appends.
pub(crate) fn append_saved_session_name(
    agent_dir: &Path,
    path: &Path,
    name: &str,
) -> anyhow::Result<()> {
    let lease = crate::lease::acquire_runtime_session_lease(path, agent_dir)?;
    let mut session = SessionFile::open_windowed(path)?;
    session.lease = Some(Arc::new(lease));
    session.persist_entry("session_info", json!({ "name": name.trim() }))?;
    Ok(())
}

/// Delete a session file: try the `trash` CLI first, fall back to unlink,
/// then the hook and the artifact partition removal.
pub(crate) fn delete_session_file(path: &Path) -> Value {
    delete_session_file_after_file_removed(path, &|_| {})
}

/// `deleteSessionFile` with its `afterFileRemoved` hook: the hook runs
/// once the file is gone but BEFORE the artifact partition's removal (the
/// job-cancel hook needs the partition registered on the store).
pub(crate) fn delete_session_file_after_file_removed(
    path: &Path,
    after_file_removed: &dyn Fn(&Path),
) -> Value {
    let trash = StdCommand::new("trash").arg("--").arg(path).output();
    let removed_by_trash = match trash {
        Ok(output) => output.status.success() || !path.exists(),
        Err(_) => false,
    };
    if removed_by_trash {
        after_file_removed(path);
        remove_session_artifacts(path);
        return json!({ "ok": true, "method": "trash" });
    }
    match std::fs::remove_file(path) {
        Ok(()) => {
            after_file_removed(path);
            remove_session_artifacts(path);
            json!({ "ok": true, "method": "unlink" })
        }
        Err(error) => json!({ "ok": false, "error": error.to_string() }),
    }
}

/// Remove the session's artifact partition
/// `<root>/session-artifacts/<id>`, only once the session file is gone.
pub(crate) fn remove_session_artifacts(session_path: &Path) {
    let Some(stem) = session_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
    else {
        return;
    };
    let Some(artifacts) = crate::scheduled_jobs::session_artifact_dir(session_path, stem) else {
        return;
    };
    let _ = std::fs::remove_dir_all(artifacts);
}

/// The RLM ledger rename for an offline saved-session rename (best effort).
pub(crate) fn ledger_rename_by_child_path(
    agent_dir: &Path,
    sessions_dir: &Path,
    child_path: &str,
    name: &str,
) {
    let ledger = crate::rlm_ledger::RlmSpawnLedger::new(agent_dir, sessions_dir, |_| {});
    if let Err(error) = ledger.append_rename_by_child_path(child_path, name) {
        eprintln!("failed to append RLM ledger rename: {error:#}");
    }
}

/// The pre-delete capture (phase 1 — the reads need the file ALIVE):
/// `TopLevel` never tombstones; a child keeps its canonical key.
pub(crate) enum SavedDeleteCapture {
    TopLevel,
    Child {
        /// The canonical session key captured while the file still existed:
        /// a symlink delete unlinks the LINK, so the tombstone uses the pre-unlink key.
        canonical_path: String,
    },
}

pub(crate) fn capture_saved_session_delete(
    session_path: &str,
    known_runtime_kind: Option<&str>,
) -> SavedDeleteCapture {
    // A non-regular file (a FIFO, a device, a directory) is never a
    // session, and opening one for reading BLOCKS indefinitely on Linux —
    // the capture reads nothing there.
    let regular = std::fs::metadata(Path::new(session_path)).is_ok_and(|meta| meta.is_file());
    let canonical_path = canonical_session_path(Path::new(session_path))
        .to_string_lossy()
        .to_string();
    let deleted_info = if regular {
        read_session_info(Path::new(session_path))
    } else {
        None
    };
    let known_child = known_runtime_kind == Some("subagent")
        || deleted_info
            .as_ref()
            .is_some_and(|info| info.parent_session_path.is_some() || info.rlm_depth > 0);
    let positively_top_level =
        !known_child && (known_runtime_kind.is_some() || deleted_info.is_some());
    if positively_top_level {
        return SavedDeleteCapture::TopLevel;
    }
    SavedDeleteCapture::Child { canonical_path }
}

/// The post-delete tombstone append (phase 2 — only a SUCCESSFUL removal
/// tombstones, or a failed delete would hide a live transcript).
pub(crate) fn tombstone_saved_session_delete_captured(
    ledger: &crate::rlm_ledger::RlmSpawnLedger,
    capture: &SavedDeleteCapture,
) {
    let SavedDeleteCapture::Child { canonical_path } = capture else {
        return;
    };
    if let Err(error) = ledger.tombstone_child_path(
        canonical_path,
        crate::rlm_ledger::RlmLedgerDeleteReason::User,
    ) {
        eprintln!("failed to append RLM ledger delete tombstone: {error:#}");
    }
}

/// The saved depth-0 sessions on disk as family rows: a parented file
/// without a recorded depth reads as -1 and stays out.
fn saved_root_rows(sessions_dir: &Path) -> Vec<FamilyRow> {
    crate::session_store::list_sessions(sessions_dir)
        .into_iter()
        .filter(|info| info.rlm_depth == 0 && info.parent_session_path.is_none())
        .map(|info| FamilyRow {
            id: info.id,
            name: info.name,
            depth: 0,
            parent_session_path: None,
        })
        .collect()
}

impl Supervisor {
    /// The roster's family-catalog rows.
    fn roster_family_rows(&self) -> Vec<FamilyRow> {
        let roster = self
            .roster
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        roster
            .entries()
            .into_iter()
            .map(|entry| {
                let summary = &entry.summary;
                FamilyRow {
                    id: summary_str(summary, "sessionId").to_string(),
                    name: summary
                        .get("sessionName")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    depth: summary_u64(summary, "rlmDepth") as u32,
                    parent_session_path: summary
                        .get("parentSessionPath")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                }
            })
            .collect()
    }

    /// A same-name, same-depth, same-parent row that is not the renamed session itself conflicts.
    /// The rows are the roster plus the saved depth-0 sessions on disk.
    async fn assert_family_name_available(&self, scope: &NameScope) -> Result<(), String> {
        let conflicts = |row: &FamilyRow| {
            row.id != scope.id
                && row.name.as_deref() == Some(scope.name.as_str())
                && row.depth == scope.depth
                && same_name_parent(row, scope)
        };
        let unavailable = || name_unavailable_error(&scope.name, scope.depth);
        if self.roster_family_rows().iter().any(conflicts) {
            return Err(unavailable());
        }
        // The saved catalog contributes depth-0 rows only, so a child
        // rename can never conflict with one.
        if scope.depth > 0 {
            return Ok(());
        }
        let Some(dir) = self.sessions_dir_path() else {
            return Ok(());
        };
        let saved = tokio::task::spawn_blocking(move || saved_root_rows(&dir))
            .await
            .map_err(|error| error.to_string())?;
        if saved.iter().any(conflicts) {
            return Err(unavailable());
        }
        Ok(())
    }

    /// The supervisor's sessions dir (the catalog's scan root).
    fn sessions_dir_path(&self) -> Option<PathBuf> {
        crate::paths::sessions_dir(&self.options.agent_dir).ok()
    }

    /// The name-reservation input: the live roster row for the path, else
    /// the saved session info; a miss answers `Session not found`.
    fn saved_session_name_scope(
        &self,
        session_path: &str,
        name: String,
    ) -> Result<NameScope, String> {
        let canonical = canonical_session_path(Path::new(session_path))
            .to_string_lossy()
            .to_string();
        let roster_row = {
            let roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            roster
                .by_session_file(&canonical)
                .map(|entry| NameScope::from_summary(&entry.summary, name.clone()))
        };
        if let Some(scope) = roster_row {
            return Ok(scope);
        }
        match read_session_info(Path::new(session_path)) {
            Some(info) => Ok(NameScope {
                id: info.id.clone(),
                name,
                depth: info.rlm_depth,
                parent_session_id: None,
                parent_session_path: info.parent_session_path,
            }),
            None => Err(format!("Session not found: {session_path}")),
        }
    }

    /// `rename_saved_session` (TS supervisor arm): the reservation ladder,
    /// then the offline catalog rename or the forward to the live worker.
    pub(crate) async fn handle_rename_saved_session(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
        enqueue_done: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::RenameSavedSession {
            active_session_id,
            session_path,
            name,
            ..
        } = command
        else {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "invalid command",
                    None,
                ))],
                false,
            );
        };
        let scope = match self.saved_session_name_scope(session_path, name.trim().to_string()) {
            Ok(scope) => scope,
            Err(error) => {
                return (
                    vec![response_line(&response_failure(
                        Some(command_id),
                        type_name,
                        &error,
                        None,
                    ))],
                    false,
                )
            }
        };
        // The reservation ladder wraps the whole arm — the offline catalog
        // rename and the live forward alike (TS `withSessionNameReservation`
        // holds the key across both).
        match self
            .with_session_name_reservation(&scope, async {
                if active_session_id.is_none() {
                    // The offline catalog rename (TS `catalog.rename`):
                    // append the session_info entry, the ledger rename,
                    // and the roster row rewrite. The file and ledger
                    // writes are blocking IO, off the runtime threads.
                    let agent_dir = self.options.agent_dir.clone();
                    let sessions_dir = self.sessions_dir_path();
                    let path = session_path.clone();
                    let name = scope.name.clone();
                    let renamed = match tokio::task::spawn_blocking(move || {
                        append_saved_session_name(&agent_dir, Path::new(&path), &name)?;
                        if let Some(sessions_dir) = sessions_dir {
                            ledger_rename_by_child_path(&agent_dir, &sessions_dir, &path, &name);
                        }
                        anyhow::Ok(())
                    })
                    .await
                    {
                        Ok(renamed) => renamed,
                        Err(error) => Err(error.into()),
                    };
                    if let Err(error) = renamed {
                        return (
                            vec![response_line(&response_failure(
                                Some(command_id),
                                type_name,
                                &error.to_string(),
                                None,
                            ))],
                            false,
                        );
                    }
                    self.rewrite_roster_session_name(session_path, &scope.name);
                    // The renamed session file can carry passive scheduled
                    // rows: the catalog snapshot's rows key off the session
                    // file (TS #2487 invalidates the shared snapshot on the
                    // saved-session rename).
                    self.invalidate_passive_catalog();
                    return (
                        vec![response_line(&response_success(
                            Some(command_id),
                            type_name,
                            None,
                        ))],
                        false,
                    );
                }
                // The live form forwards to the owning worker (TS rewrites
                // the selector onto the resolved summary's ids).
                self.route_client_command_ordered(
                    command,
                    client_id,
                    attached,
                    command_id.to_string(),
                    type_name.to_string(),
                    None,
                    enqueue_done,
                )
                .await
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    &error,
                    None,
                ))],
                false,
            ),
        }
    }

    /// The rename reservation ladder (TS `withSessionNameReservation` +
    /// `assertSupervisorSessionNameAvailable`, the supervisor's
    /// daemon-owned name uniqueness): reserve the scope's
    /// `[depth, parent, name]` key, assert family name availability, run
    /// `action` under the reservation, and release the key on every exit —
    /// a same-key concurrent rename fails with the unavailability error,
    /// and a family conflict fails before the action runs. The live
    /// `rename`/`set_session_name` forwards and the saved-session arm
    /// share this one ladder.
    pub(crate) async fn with_session_name_reservation<T>(
        &self,
        scope: &NameScope,
        action: impl std::future::Future<Output = T>,
    ) -> Result<T, String> {
        let key = reservation_key(scope);
        let reserved = {
            let mut pending = self
                .pending_session_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.insert(key.clone())
        };
        if !reserved {
            return Err(name_unavailable_error(&scope.name, scope.depth));
        }
        let output = match self.assert_family_name_available(scope).await {
            Ok(()) => Ok(action.await),
            Err(error) => Err(error),
        };
        self.pending_session_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        output
    }

    /// The name-reservation scope for a LIVE session's rename forward
    /// (TS `summaryNameReservationInput` over the routed worker's matched
    /// summary): the target's roster row, the same fields
    /// [`Self::saved_session_name_scope`] reads for a saved row.
    pub(crate) fn live_session_name_scope(
        &self,
        active_session_id: &str,
        name: String,
    ) -> Result<NameScope, String> {
        let scope = {
            let roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            roster
                .by_active_session_id(active_session_id)
                .map(|entry| NameScope::from_summary(&entry.summary, name))
        };
        scope.ok_or_else(|| format!("Unknown active session: {active_session_id}"))
    }

    pub(crate) fn apply_live_rename_summary(
        &self,
        active_session_id: &str,
        response: &DaemonResponse,
        fallback_name: &str,
    ) {
        let persisted_name = response
            .data
            .as_ref()
            .and_then(|data| data.get("sessionName"))
            .and_then(Value::as_str)
            .unwrap_or(fallback_name);
        let counter = response
            .data
            .as_ref()
            .and_then(|data| data.get("rosterDeltaSequence"))
            .and_then(Value::as_u64);
        let instance = response
            .data
            .as_ref()
            .and_then(|data| data.get("workerInstanceId"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let changed = {
            let mut roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !roster.accept_roster_pull(active_session_id, instance, counter) {
                return;
            }
            let Some(entry) = roster.by_active_session_id(active_session_id).cloned() else {
                return;
            };
            let mut summary = match response.data.as_ref().filter(|data| data.is_object()) {
                Some(fresh) if fresh.get("sessionId").and_then(Value::as_str).is_some() => {
                    fresh.clone()
                }
                _ => entry.summary.clone(),
            };
            if summary.get("telemetryDisabled").is_none() {
                if let Some(disabled) = entry.summary.get("telemetryDisabled") {
                    summary["telemetryDisabled"] = disabled.clone();
                }
            }
            summary["sessionName"] = json!(persisted_name);
            let worker_id = entry.worker_id.clone();
            let status_label = entry.status_label;
            Some(roster.write_summary(summary, worker_id.as_deref(), status_label.as_deref()))
        };
        if let Some(entry) = changed {
            self.push_roster_update(vec![entry], Vec::new());
        }
    }

    pub(crate) fn apply_rename_saved_session_roster_update(
        &self,
        worker_id: &str,
        session_path: &str,
        trimmed_name: &str,
        response: &mut DaemonResponse,
    ) {
        if !response.success {
            return;
        }
        if response.data.is_some() {
            self.apply_live_rename_summary(worker_id, response, trimmed_name);
            response.data = None;
        } else {
            self.rewrite_roster_session_name(session_path, trimmed_name);
        }
    }

    pub(crate) fn rewrite_roster_session_name(&self, session_path: &str, name: &str) {
        let canonical = canonical_session_path(Path::new(session_path))
            .to_string_lossy()
            .to_string();
        let changed = {
            let mut roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = roster.by_session_file(&canonical).cloned() else {
                return;
            };
            let mut summary = entry.summary.clone();
            summary["sessionName"] = json!(name);
            let worker_id = entry.worker_id.clone();
            let status_label = entry.status_label;
            Some(roster.write_summary(summary, worker_id.as_deref(), status_label.as_deref()))
        };
        if let Some(entry) = changed {
            self.push_roster_update(vec![entry], Vec::new());
        }
    }

    /// `delete_saved_session` selector-less: refuse the active session, let a live connected worker
    /// own the delete, tombstone the ledger, delete the file, drop the roster row.
    pub(crate) async fn handle_delete_saved_session(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::DeleteSavedSession { session_path, .. } = command else {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "invalid command",
                    None,
                ))],
                false,
            );
        };
        let canonical = canonical_session_path(Path::new(session_path))
            .to_string_lossy()
            .to_string();
        let roster_entry = {
            let roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            roster.by_session_file(&canonical).cloned()
        };
        if let Some(entry) = roster_entry.as_ref() {
            let active = entry
                .summary
                .get("activeSessionId")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty());
            if active {
                return (
                    vec![response_line(&response_failure(
                        Some(command_id),
                        type_name,
                        "Cannot delete the currently active session",
                        None,
                    ))],
                    false,
                );
            }
        }
        // A worker still hosting the file owns the delete; another
        // client's worker is invisible (the unknown-target error).
        if let Some(owner) = self.registry.find_by_session_file(session_path).await {
            let owner_id = {
                let descriptor = owner.descriptor.lock().await;
                descriptor.owner_client_id.clone()
            };
            if owner_id.is_some_and(|owner| owner != client_id) {
                return (
                    vec![response_line(&response_failure(
                        Some(command_id),
                        type_name,
                        &format!("Unknown active session: {session_path}"),
                        None,
                    ))],
                    false,
                );
            }
            if self.is_live_connected_worker(&owner).await {
                let mut response = self
                    .forward_with_catalog_timeout(&owner, command, client_id)
                    .await;
                response.id = Some(command_id.to_string());
                // The owning worker deleted the file: its binding dies with
                // it (no successor worker can ever take the file over).
                if response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("ok"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    self.session_bindings.forget_file(&canonical);
                }
                return (vec![response_line(&response)], false);
            }
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "Session worker is recovering; retry the delete once it is reachable",
                    None,
                ))],
                false,
            );
        }
        let ledger = match self.rlm_spawn_ledger_for(None).await {
            Ok(ledger) => ledger,
            Err(error) => {
                return (
                    vec![response_line(&response_failure(
                        Some(command_id),
                        type_name,
                        &error.to_string(),
                        None,
                    ))],
                    false,
                );
            }
        };
        // Phase 1 while the file is alive; the tombstone waits for the
        // removal to SUCCEED (see `capture_saved_session_delete`). An
        // unreadable capture is the unknown-kind one: the tombstone pass
        // finds no edge at a top-level path.
        let known_runtime_kind = roster_entry
            .as_ref()
            .and_then(|entry| entry.summary.get("runtimeKind"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let capture = {
            let session_path = session_path.clone();
            tokio::task::spawn_blocking(move || {
                capture_saved_session_delete(&session_path, known_runtime_kind.as_deref())
            })
            .await
            .unwrap_or_else(|_| SavedDeleteCapture::Child {
                canonical_path: canonical.clone(),
            })
        };
        // The delete unlinks the transcript and its descendants' artifacts:
        // their spend must be in the usage ledger first.
        let moved = self.reconcile_usage(Path::new(session_path)).await;
        let path = PathBuf::from(session_path);
        let result = tokio::task::spawn_blocking(move || {
            let result = delete_session_file(&path);
            if result.get("ok").and_then(Value::as_bool) == Some(true) {
                tombstone_saved_session_delete_captured(&ledger, &capture);
            }
            result
        })
        .await
        .unwrap_or_else(|error| json!({ "ok": false, "error": error.to_string() }));
        let removed = result.get("ok").and_then(Value::as_bool) == Some(true);
        if removed {
            // A deleted session file can carry passive scheduled rows: the catalog must rescan.
            self.invalidate_passive_catalog();
            // The deleted file's binding dies with it: a stale id for the
            // session can never rebind again. `canonical` was resolved while
            // the file still existed - the same key the table stores.
            self.session_bindings.forget_file(&canonical);
            // The rows whose totals the reconcile moved ride the same push.
            let (changed, removed_ids) = {
                let mut roster = self
                    .roster
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let removed_ids = match roster_entry {
                    Some(entry) => {
                        roster.delete(&entry.agent_id);
                        vec![entry.agent_id]
                    }
                    None => Vec::new(),
                };
                (roster.restamp_spend(&moved), removed_ids)
            };
            self.push_roster_update(changed, removed_ids);
        } else {
            self.push_spend(&moved);
        }
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                Some(result),
            ))],
            false,
        )
    }

    /// `list_agent_peers`: the requester authenticates with its worker
    /// token; every other live ready connected worker answers as a peer.
    pub(crate) async fn handle_list_agent_peers(
        self: &Arc<Self>,
        command: &DaemonCommand,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::ListAgentPeers { worker_token, .. } = command else {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "invalid command",
                    None,
                ))],
                false,
            );
        };
        let Some(requester) = self.registry.find_by_token(worker_token).await else {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "Worker authentication failed",
                    None,
                ))],
                false,
            );
        };
        let mut peers = Vec::new();
        for resident in self.registry.list().await {
            if resident.worker_id == requester.worker_id
                || !self.is_live_connected_worker(&resident).await
            {
                continue;
            }
            let (root_active_session_id, worker_instance_id) = {
                let descriptor = resident.descriptor.lock().await;
                (
                    descriptor.root_active_session_id.clone(),
                    descriptor.worker_instance_id.clone(),
                )
            };
            if root_active_session_id.is_empty() {
                continue;
            }
            let summary = {
                let roster = self
                    .roster
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                roster
                    .by_active_session_id(&root_active_session_id)
                    .map(|entry| entry.summary.clone())
            };
            if let Some(summary) = summary {
                // A replacement may not have pushed yet. Never serve the old
                // process's snapshot as the new resident's live state.
                if summary
                    .get("workerInstanceId")
                    .and_then(Value::as_str)
                    .is_some_and(|instance| Some(instance) != worker_instance_id.as_deref())
                {
                    continue;
                }
                peers.push(agent_peer_summary(&summary));
            }
        }
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                Some(json!({ "peers": peers })),
            ))],
            false,
        )
    }
}

/// The roster row's summary projected onto the agent-message peer shape.
fn agent_peer_summary(summary: &Value) -> Value {
    let mut peer = json!({
        "activeSessionId": summary
            .get("activeSessionId")
            .and_then(Value::as_str)
            .or_else(|| summary.get("id").and_then(Value::as_str))
            .unwrap_or_default(),
        "sessionId": summary_str(summary, "sessionId"),
        "runtimeKind": summary
            .get("runtimeKind")
            .and_then(Value::as_str)
            .unwrap_or("top-level"),
        "cwd": summary_str(summary, "cwd"),
        "isStreaming": summary_bool(summary, "isStreaming"),
        "unfinishedActionCount": summary_u64(summary, "unfinishedActionCount"),
    });
    if let Some(name) = summary.get("sessionName").and_then(Value::as_str) {
        peer["sessionName"] = json!(name);
    }
    for key in [
        "parentActiveSessionId",
        "parentSessionId",
        "parentSessionPath",
        // The child's live note and tool count ride the peer rows: the
        // parent registry's roster read joins them onto its subagent rows.
        "progressNote",
        "toolUseCount",
        "workerInstanceId",
        "rosterDeltaSequence",
    ] {
        if let Some(value) = summary.get(key).filter(|value| !value.is_null()) {
            peer[key] = value.clone();
        }
    }
    if let Some(file) = summary.get("sessionFile").and_then(Value::as_str) {
        peer["sessionPath"] = json!(file);
    }
    if let Some(depth) = summary.get("rlmDepth").and_then(Value::as_u64) {
        peer["rlmDepth"] = json!(depth);
    }
    if let Some(kind) = summary.get("rosterStatus").and_then(Value::as_str) {
        peer["status"] = json!(kind);
    } else {
        peer["status"] = json!("idle");
    }
    if let Some(child_id) = summary.get("rlmChildId").and_then(Value::as_str) {
        peer["rlmChildId"] = json!(child_id);
    }
    peer
}

impl Worker {
    /// `rename_saved_session`: a live target renames through the session's
    /// own rename path (answering with no data); an offline file gets the catalog append.
    pub(crate) fn handle_rename_saved_session(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("rename_saved_session") {
            return response;
        }
        let name = payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty() {
            return response_failure(
                None,
                "rename_saved_session",
                "Session name cannot be empty",
                None,
            );
        }
        let session_path = payload
            .get("sessionPath")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let own_file = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.store.as_ref().is_some_and(|store| {
                !store.path.as_os_str().is_empty()
                    && same_canonical_session_path(&store.path, Path::new(session_path))
            })
        };
        if own_file {
            // Return the stamped rename summary so the supervisor can update
            // and fence its live roster synchronously; the supervisor strips
            // `data` before sending the client response.
            let mut payload = Map::new();
            payload.insert("name".to_string(), json!(name));
            return self.handle_rename("rename_saved_session", &Value::Object(payload));
        }
        let path = Path::new(session_path);
        if read_session_info(path).is_none() {
            return response_failure(
                None,
                "rename_saved_session",
                &format!("Session not found: {session_path}"),
                None,
            );
        }
        match append_saved_session_name(&self.config.agent_dir, path, &name) {
            Ok(()) => response_success(None, "rename_saved_session", None),
            Err(error) => response_failure(None, "rename_saved_session", &error.to_string(), None),
        }
    }

    /// `delete_saved_session`: refuse the live session, tombstone the
    /// ledger, delete the file and its artifacts, answer the delete result.
    pub(crate) async fn handle_delete_saved_session(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("delete_saved_session") {
            return response;
        }
        let session_path = payload
            .get("sessionPath")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let path = Path::new(session_path);
        let own_file = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.store.as_ref().is_some_and(|store| {
                !store.path.as_os_str().is_empty() && same_canonical_session_path(&store.path, path)
            })
        };
        if own_file {
            return response_failure(
                None,
                "delete_saved_session",
                "Cannot delete the currently active session",
                None,
            );
        }
        let sessions_dir = crate::paths::sessions_dir(&self.config.agent_dir)
            .unwrap_or_else(|_| self.config.agent_dir.join("sessions"));
        // Phase 1 while the file is alive; the tombstone waits for a
        // successful removal (see `capture_saved_session_delete`).
        let capture = capture_saved_session_delete(session_path, None);
        // The hook runs between the file's removal and the partition's
        // removal — the durable job cancel (needs the partition registered).
        let result = delete_session_file_after_file_removed(path, &|deleted| {
            self.cancel_deleted_session_jobs(deleted);
        });
        if result.get("ok").and_then(Value::as_bool) == Some(true) {
            let ledger = crate::rlm_ledger::RlmSpawnLedger::new(
                &self.config.agent_dir,
                &sessions_dir,
                |_| {},
            );
            tombstone_saved_session_delete_captured(&ledger, &capture);
            self.scheduled.wake().await;
        }
        response_success(None, "delete_saved_session", Some(result))
    }
}

#[cfg(test)]
mod tombstone_usage_tests {
    use super::*;
    use serde_json::json;

    /// The two phases in one call; the real delete handler keeps them
    /// SPLIT. Only the tests use the combined shape.
    fn tombstone_saved_session_delete(
        agent_dir: &Path,
        sessions_dir: &Path,
        session_path: &str,
        known_runtime_kind: Option<&str>,
    ) {
        let capture = capture_saved_session_delete(session_path, known_runtime_kind);
        let ledger = crate::rlm_ledger::RlmSpawnLedger::new(agent_dir, sessions_dir, |_| {});
        tombstone_saved_session_delete_captured(&ledger, &capture);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pa-saved-del-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_child_with_usage(dir: &Path) -> PathBuf {
        let mut session = SessionFile::create("/work", None, 0);
        let path = dir.join(format!("{}.jsonl", session.session_id()));
        session.set_path(path.clone());
        session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
        session.rewrite().unwrap();
        let usage_row = json!({
            "type": "message", "id": "m1",
            "message": {
                "role": "assistant",
                "usage": {
                    "input": 2_000, "output": 200, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 2_200,
                    "cost": { "input": 0.35, "output": 0.05, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.4 }
                }
            }
        });
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(file, "{usage_row}").unwrap();
        }
        path
    }

    #[test]
    fn top_level_deletes_never_capture() {
        let root = temp_dir("top-level");
        let agent_dir = root.join("agent");
        let sessions_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let top = write_child_with_usage(&sessions_dir);
        tombstone_saved_session_delete(
            &agent_dir,
            &sessions_dir,
            &top.to_string_lossy(),
            Some("top-level"),
        );
        let ledger = crate::rlm_ledger::RlmSpawnLedger::new(&agent_dir, &sessions_dir, |_| {});
        assert!(
            ledger.edges(true).unwrap().is_empty(),
            "no edges, no tombstone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_delete_tombstones_the_edge_keyed_at_the_target() {
        let root = temp_dir("symlink-del");
        let agent_dir = root.join("agent");
        let sessions_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let (parent, child) = {
            let parent = sessions_dir.join("p.jsonl");
            let child = write_child_with_usage(&sessions_dir);
            std::fs::write(&parent, "{}").unwrap();
            (parent, child)
        };
        let ledger = crate::rlm_ledger::RlmSpawnLedger::new(&agent_dir, &sessions_dir, |_| {});
        ledger
            .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
                child_id: "sub-9".into(),
                parent: parent.to_string_lossy().into(),
                child: child.to_string_lossy().into(),
                depth: 1,
                name: "w".into(),
                factory: None,
                decision_child: false,
                refine_child: false,
                subagent_effort: None,
            })
            .unwrap();
        // The delete goes through a final-component symlink: the capture
        // happens while the link exists, then phase 2 must still key the
        // edge at the target.
        let link = sessions_dir.join("link-to-child.jsonl");
        std::os::unix::fs::symlink(&child, &link).unwrap();
        let capture = capture_saved_session_delete(&link.to_string_lossy(), Some("subagent"));
        std::fs::remove_file(&link).unwrap();
        tombstone_saved_session_delete_captured(&ledger, &capture);
        let edges = ledger.edges(true).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(
            edges[0].deleted,
            Some(crate::rlm_ledger::RlmLedgerDeleteReason::User),
            "the pre-unlink key tombstones the edge the symlink pointed at"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_regular_session_path_captures_nothing() {
        // A short canonical root: the socket path must fit SUN_LEN, and the
        // capture reports the canonical path.
        let root = Path::new("/tmp")
            .canonicalize()
            .unwrap()
            .join(format!("pa-fifo-del-{}", uuid::Uuid::new_v4()));
        let agent_dir = root.join("agent");
        let sessions_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let parent = sessions_dir.join("p.jsonl");
        std::fs::write(&parent, "{}").unwrap();
        let fifo = sessions_dir.join("fifo.jsonl");
        std::os::unix::net::UnixListener::bind(&fifo).unwrap();
        let ledger = crate::rlm_ledger::RlmSpawnLedger::new(&agent_dir, &sessions_dir, |_| {});
        ledger
            .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
                child_id: "sub-9".into(),
                parent: parent.to_string_lossy().into(),
                child: fifo.to_string_lossy().into(),
                depth: 1,
                name: "w".into(),
                factory: None,
                decision_child: false,
                refine_child: false,
                subagent_effort: None,
            })
            .unwrap();
        let capture = capture_saved_session_delete(&fifo.to_string_lossy(), None);
        match &capture {
            SavedDeleteCapture::Child { canonical_path } => {
                assert_eq!(canonical_path, &fifo.to_string_lossy());
            }
            SavedDeleteCapture::TopLevel => {
                panic!("an unreadable non-regular path is never positively top-level")
            }
        }
        tombstone_saved_session_delete_captured(&ledger, &capture);
        let edges = ledger.edges(true).unwrap();
        assert_eq!(
            edges[0].deleted,
            Some(crate::rlm_ledger::RlmLedgerDeleteReason::User),
            "the tombstone still lands bare"
        );
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;

    fn saved_session(dir: &Path, name: Option<&str>) -> PathBuf {
        let mut session = SessionFile::create("/work", None, 0);
        let path = dir.join(crate::session_store::session_file_name(
            session.session_id(),
        ));
        session.set_path(path.clone());
        session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
        if let Some(name) = name {
            session.append_session_info(name);
        }
        session.rewrite().unwrap();
        path
    }

    #[test]
    fn a_saved_rename_appends_one_session_info_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved_session(dir.path(), None);
        let before = std::fs::read(&path).unwrap();
        let leaf: Value = serde_json::from_slice(
            before
                .trim_ascii_end()
                .rsplit(|byte| *byte == b'\n')
                .next()
                .unwrap(),
        )
        .unwrap();

        append_saved_session_name(&dir.path().join("agent"), &path, " renamed ").unwrap();

        let after = std::fs::read(&path).unwrap();
        assert!(
            after.starts_with(&before),
            "the existing rows stay byte-identical"
        );
        let appended: Value = serde_json::from_slice(after[before.len()..].trim_ascii()).unwrap();
        assert_eq!(appended["type"], "session_info");
        assert_eq!(appended["name"], "renamed");
        assert_eq!(appended["parentId"], leaf["id"]);
        assert_eq!(
            read_session_info(&path).unwrap().name.as_deref(),
            Some("renamed")
        );
    }

    #[test]
    fn a_saved_rename_refuses_a_file_a_live_worker_owns() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        let path = saved_session(dir.path(), Some("before"));
        let before = std::fs::read(&path).unwrap();
        let _worker = crate::lease::acquire_runtime_session_lease(&path, &agent_dir).unwrap();

        let error = append_saved_session_name(&agent_dir, &path, "after").unwrap_err();

        assert!(
            error
                .downcast_ref::<crate::lease::SessionAlreadyActiveError>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn only_root_renames_scan_the_saved_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        let supervisor = Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .unwrap();
        let sessions_dir = crate::paths::sessions_dir(&agent_dir).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let saved = saved_session(&sessions_dir, Some("taken"));
        // The catalog scan backfills the info sidecar of every file it folds.
        let sidecar = saved.with_extension("info-cache.json");
        let scope = |depth, parent_session_path: Option<&str>| NameScope {
            id: "renamed".to_string(),
            name: "taken".to_string(),
            depth,
            parent_session_id: None,
            parent_session_path: parent_session_path.map(str::to_string),
        };

        assert_eq!(
            supervisor
                .assert_family_name_available(&scope(1, Some("/parent.jsonl")))
                .await,
            Ok(())
        );
        assert!(
            !sidecar.exists(),
            "a child rename never reads the saved catalog"
        );

        assert_eq!(
            supervisor
                .assert_family_name_available(&scope(0, None))
                .await,
            Err(name_unavailable_error("taken", 0))
        );
        assert!(sidecar.exists());
    }
}
