use super::{
    anyhow, describe_failure, json, lock, oneshot, AbortSignal, Duration, ExecuteOptions,
    ExecuteResult, ExecuteStatus, InternalExecuteResult, ReplKernelManager, Request, RestoreResult,
    SnapshotResult, Value, FACTIVITY_SETTLE_TIMEOUT_MS, FACTIVITY_WATCH_TIMEOUT_MS_CAP,
    FACTORY_ACTIVITY_ACTIONS, MCP_STATUS_SETTLE_MARGIN_MS, SNAPSHOT_EXECUTION_TIMEOUT_MS,
};

impl ReplKernelManager {
    /// Execute one cell. Refreshes the on-disk snapshot after real work so a later resume (or a
    /// crash before graceful shutdown) revives namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-flight protocol repair fails or the enqueued execution fails.
    pub async fn execute(&self, code: &str, opts: ExecuteOptions) -> anyhow::Result<ExecuteResult> {
        self.execute_bounded(code, opts, /*execution_timeout_ms*/ None)
            .await
    }

    /// The bounded entry onto the shared execute path: the provisioner's
    /// runtime bootstrap passes its bound, so a lost bootstrap frame fails
    /// the boot loudly instead of parking it forever.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-flight protocol repair fails, or when the
    /// enqueued execution fails (kernel error, timeout, or aborted request).
    pub(crate) async fn execute_bounded(
        &self,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<ExecuteResult> {
        self.wait_for_protocol_repair(opts.signal.as_ref()).await?;
        let result = self
            .enqueue_execute(code, opts, execution_timeout_ms)
            .await?;
        // An ok cell that settled committed its namespace changes: refresh
        // the snapshot, or a crash would revive a namespace missing the cell.
        // A detached call's cell is still running: its continuation schedules
        // the snapshot at its own settlement.
        if result.result.status == ExecuteStatus::Ok && result.result.detached.is_none() {
            self.schedule_snapshot();
        }
        Ok(result.result)
    }

    /// Queue and run a cell, serializing against all other executions.
    async fn enqueue_execute(
        &self,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<InternalExecuteResult> {
        self.enqueue_request(
            Request::Execute {
                code: code.to_string(),
                runtime_bootstrap: opts.runtime_bootstrap,
            },
            opts,
            execution_timeout_ms,
        )
        .await
    }

    /// Inspect or stop a kernel-owned bash handle without waiting behind a cell.
    /// Does not boot an idle kernel. The caller scopes this manager to its session.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, or the request to the kernel fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        // The runtime's pre-validation answers with a protocol error that carries no request id;
        // mirror the contract locally and fail fast.
        if !matches!(action, "list" | "tail" | "kill") {
            return Err(anyhow!("unknown bash activity action"));
        }
        let requires_id = action != "list" && activity_id.map_or("", str::trim).is_empty();
        if requires_id {
            return Err(anyhow!(
                "bash activity tail/kill requires string activityId"
            ));
        }
        if action == "tail" && !(1..=200).contains(&lines) {
            return Err(anyhow!("lines must be an integer between 1 and 200"));
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .bash_activity_waiters
            .insert(request_id.clone(), tx);
        let frame = json!({"type": "bash_activity", "id": request_id, "action": action,
                           "activityId": activity_id, "lines": lines});
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded)
                .bash_activity_waiters
                .remove(&request_id);
            return Err(error);
        }
        let Ok(Ok(fields)) = tokio::time::timeout(Duration::from_secs(3), rx).await else {
            lock(&self.inner.guarded)
                .bash_activity_waiters
                .remove(&request_id);
            return Err(anyhow!("Kernel bash activity request did not settle"));
        };
        if fields.get("status").and_then(Value::as_str) != Some("ok") {
            return Err(anyhow!(
                "{}",
                fields
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Kernel bash activity failed")
            ));
        }
        Ok(fields)
    }

    /// Run one out-of-band `factory_activity` request against the kernel's
    /// factory executor: the `/factory` view's bridge lane. Like
    /// [`Self::bash_activity`] this bypasses the cell FIFO (a running turn
    /// must never delay the live view) and never boots an idle kernel.
    ///
    /// `action` is one of `graph`/`status`/`watch`/`run`/`stop`/`resume`/
    /// `library` (the machine library's list/graph reads), `node` (one run
    /// state's detail) and `peek` (the all-session overview's arming-free
    /// live list, which takes no target); `run_id`/`spec_id` carry the
    /// target, `selector` picks a node's `(entry, instance)`, and
    /// `timeout_ms` bounds a watch.
    /// The kernel owns the run registry, so the reply is the kernel's
    /// result payload verbatim.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the action or
    /// arguments are invalid, or the request does not settle inside its
    /// per-action bound (a watch gets its own timeout plus a margin; every
    /// other action gets a fixed settle bound).
    pub async fn factory_activity(
        &self,
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
        selector: Option<(u64, u64)>,
    ) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        if !FACTORY_ACTIVITY_ACTIONS.contains(&action) {
            return Err(anyhow!("unknown factory activity action"));
        }
        let timeout_ms = timeout_ms.unwrap_or(0).min(FACTIVITY_WATCH_TIMEOUT_MS_CAP);
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .factory_activity_waiters
            .insert(request_id.clone(), tx);
        let frame = json!({
            "type": "factory_activity",
            "id": request_id,
            "action": action,
            "runId": run_id,
            "specId": spec_id,
            "timeoutMs": timeout_ms,
            "entry": selector.map(|(entry, _)| entry),
            "instance": selector.map(|(_, instance)| instance),
        });
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded)
                .factory_activity_waiters
                .remove(&request_id);
            return Err(error);
        }
        // The bound: a watch waits at most its declared timeout, so the
        // margin covers the executor's own settle work; every other action
        // settles inside a fixed window (run/stop/resume issue child
        // requests through the supervisor, which stay well under it).
        let bound_ms = FACTIVITY_SETTLE_TIMEOUT_MS
            + if action == "watch" {
                timeout_ms + FACTIVITY_SETTLE_TIMEOUT_MS
            } else {
                0
            };
        let Ok(Ok(mut fields)) = tokio::time::timeout(Duration::from_millis(bound_ms), rx).await
        else {
            lock(&self.inner.guarded)
                .factory_activity_waiters
                .remove(&request_id);
            return Err(anyhow!("Kernel factory activity request did not settle"));
        };
        if let Some(object) = fields.as_object_mut() {
            object.remove("event");
            object.remove("id");
        }
        if fields.get("status").and_then(Value::as_str) != Some("ok") {
            return Err(anyhow!(
                "{}",
                fields
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Kernel factory activity failed")
            ));
        }
        fields
            .as_object_mut()
            .and_then(|object| object.remove("result"))
            .ok_or_else(|| anyhow!("Kernel factory activity reply carried no result"))
    }

    // -------------------------------------------------------- state ops API

    /// Serialize the user namespace to disk (best-effort, per-variable).
    /// `None` when the kernel isn\'t running or no snapshot target was
    /// configured. Never fails on kernel errors; they land in diagnostics.
    pub async fn snapshot_state(&self) -> Option<SnapshotResult> {
        self.capture_snapshot(None, false).await
    }

    /// Persist the namespace, then remove variables above the per-variable cap.
    pub async fn prune_oversized_variables(&self) -> Option<SnapshotResult> {
        self.capture_snapshot(Some(SNAPSHOT_EXECUTION_TIMEOUT_MS), true)
            .await
    }

    /// Revive a previously snapshotted namespace into the kernel. Call right after `start()` and
    /// before the runtime bootstrap, which then refreshes live handles.
    pub async fn restore_state(&self) -> Option<RestoreResult> {
        self.perform_restore(false).await
    }

    /// Arm the one-shot post-restore snapshot skip (see `RestoredNamespaceSkip`);
    /// call after the bootstrap succeeds. No-op when no non-repair restore was attempted.
    pub fn mark_restored_namespace_fresh(&self) {
        self.inner.mark_restored_namespace_fresh();
    }

    /// The host-side failure of the last restore attempt (an authentication
    /// refusal, a staging deferral, or a runtime load failure), if one
    /// happened: `None` while the saved namespace is intact.
    #[must_use]
    pub fn restore_failure(&self) -> Option<String> {
        self.inner.restore_failure()
    }

    /// Live user-defined top-level names, or `None` if the kernel isn\'t running.
    pub async fn list_namespace_names(&self, signal: Option<AbortSignal>) -> Option<Vec<String>> {
        if !self.is_running() {
            return None;
        }
        let opts = ExecuteOptions {
            internal: true,
            signal,
            ..ExecuteOptions::default()
        };
        match self.enqueue_request(Request::ListNames, opts, None).await {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                let names = r
                    .done_fields
                    .as_ref()
                    .and_then(|fields| fields.get("names"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                Some(names)
            }
            Ok(r) => {
                self.inner.append_diagnostic(&format!(
                    "namespace listing failed: {}",
                    describe_failure(&r.result)
                ));
                None
            }
            Err(error) => {
                self.inner
                    .append_diagnostic(&format!("namespace listing error: {error:#}"));
                None
            }
        }
    }

    /// Per-server MCP tool listing (the runtime `mcp_status` request): one entry per requested
    /// server or the error string when that server failed or timed out. `None` when the kernel
    /// isn't running.
    ///
    /// The listing opens each not-yet-connected server (bounded by
    /// `per_server_timeout_ms`), so the call can take seconds; callers
    /// bound it with their own deadline.
    ///
    /// The request rides the dedicated MCP status lane (the eager
    /// background settle and the connections view are its callers): the
    /// done event settles by request id, so the listing NEVER occupies
    /// the manager's execution queue — a slow or unreachable server
    /// would otherwise park the user's first python cell behind its
    /// handshake for up to the per-server timeout (the pre-bar review's
    /// finding). The kernel runtime's own dedicated lane keeps its
    /// serve loop free the same way, and the registry's per-server locks
    /// still join an early user call onto the same in-flight open.
    pub async fn mcp_tool_listing(
        &self,
        servers: &[String],
        per_server_timeout_ms: u64,
    ) -> Option<Vec<Value>> {
        if !self.is_running() {
            return None;
        }
        if servers.is_empty() {
            return Some(Vec::new());
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .mcp_status_waiters
            .insert(request_id.clone(), tx);
        let frame = json!({
            "type": "mcp_status",
            "id": request_id,
            "servers": servers,
            "timeout_ms": per_server_timeout_ms,
        });
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded)
                .mcp_status_waiters
                .remove(&request_id);
            self.inner
                .append_diagnostic(&format!("mcp tool listing error: {error:#}"));
            return None;
        }
        // The kernel lists every server concurrently, each bounded by the
        // per-server timeout, so the settle bound is one timeout plus the
        // serve work's margin — a wedged reply never hangs the caller.
        let bound_ms = per_server_timeout_ms.saturating_add(MCP_STATUS_SETTLE_MARGIN_MS);
        let Ok(Ok(fields)) = tokio::time::timeout(Duration::from_millis(bound_ms), rx).await else {
            lock(&self.inner.guarded)
                .mcp_status_waiters
                .remove(&request_id);
            self.inner
                .append_diagnostic("mcp tool listing did not settle inside the per-server bound");
            return None;
        };
        match fields.get("status").and_then(Value::as_str) {
            Some("ok") => {
                let connections = fields.get("connections").and_then(Value::as_array).cloned();
                Some(connections.unwrap_or_default())
            }
            status => {
                self.inner.append_diagnostic(&format!(
                    "mcp tool listing failed: {}",
                    status.unwrap_or("unset status")
                ));
                None
            }
        }
    }
}
