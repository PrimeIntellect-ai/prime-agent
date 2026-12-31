//! Event dispatch: kernel protocol events routed to streams, display updates,
//! and background output buffers.

use super::{
    append_truncated, lock, parse_attachment_display, parse_diff_display, parse_sent_agent_message,
    Arc, Event, ExecBuffers, ExecuteStatus, Guarded, Inner, KernelBashActivity, KernelBashCommands,
    KernelError, StreamName, Value, AGENT_MESSAGE_DISPLAY_MIME, ATTACHMENT_DISPLAY_MIME,
    BASH_ACTIVITY_DISPLAY_MIME, BASH_COMMAND_DISPLAY_MIME, DIFF_DISPLAY_MIME,
    INBOX_MESSAGE_DISPLAY_MIME, MAX_ATTACHMENT_DATA_CHARS, MAX_BACKGROUND_OUTPUT_CHARS,
    TRANSCRIPT_READ_DISPLAY_MIME,
};

impl Inner {
    pub(crate) fn handle_event(self: &Arc<Self>, event: Event) {
        match event {
            Event::Display { id, ref data } => {
                if let Some(activity) = data.get(BASH_ACTIVITY_DISPLAY_MIME) {
                    let Some(obj) = activity.as_object() else {
                        return;
                    };
                    let activity_id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
                    let pid = obj.get("pid").and_then(Value::as_i64).unwrap_or_default();
                    let active = obj.get("active").and_then(Value::as_bool);
                    let awaited_snapshot = obj.get("awaitedSnapshot");
                    if activity_id.len() == 32
                        && activity_id.chars().all(|c| c.is_ascii_hexdigit())
                        && pid > 0
                        && matches!(active, Some(true | false))
                        && matches!(awaited_snapshot, None | Some(Value::Bool(_)))
                    {
                        let mut settled = false;
                        let mut released_handle = false;
                        {
                            let mut g = lock(&self.guarded);
                            if active == Some(true) {
                                g.background_bash_handles
                                    .entry(activity_id.to_string())
                                    .and_modify(|activity| {
                                        if awaited_snapshot == Some(&Value::Bool(true)) {
                                            activity.awaited_snapshot = true;
                                        }
                                    })
                                    .or_insert(KernelBashActivity {
                                        pid: pid as i32,
                                        awaited_snapshot: awaited_snapshot
                                            == Some(&Value::Bool(true)),
                                    });
                            } else if g
                                .background_bash_handles
                                .get(activity_id)
                                .is_some_and(|activity| activity.pid == pid as i32)
                            {
                                released_handle =
                                    g.background_bash_handles.remove(activity_id).is_some();
                                settled = g.background_bash_handles.is_empty();
                            }
                        }
                        if released_handle {
                            self.pending_detached_completions.notify_release();
                        }
                        if settled {
                            self.notify_background_work_settled();
                        }
                    }
                    return;
                }
                self.dispatch_display(id.as_deref(), data);
            }
            Event::Ready { protocol } => {
                let ready_tx = lock(&self.guarded)
                    .lifecycle
                    .starting_mut()
                    .and_then(|starting| starting.ready_tx.take());
                if let Some(tx) = ready_tx {
                    let _ = tx.send(Ok(protocol));
                }
            }
            Event::HostRequest { id, data } => self.start_host_request(&id, data),
            Event::Stdout { id, text } => {
                self.route_stream(id.as_deref(), StreamName::Stdout, &text);
            }
            Event::Stderr { id, text } => {
                self.route_stream(id.as_deref(), StreamName::Stderr, &text);
            }
            Event::Result { id, text } => {
                let execution = lock(&self.guarded).active_execution(&id);
                if let Some(execution) = execution {
                    lock(&execution.buffers).result = Some(text);
                }
            }
            Event::Error {
                id,
                ename,
                evalue,
                traceback,
            } => {
                let execution = id
                    .as_deref()
                    .and_then(|id| lock(&self.guarded).active_execution(id));
                match (execution, id) {
                    (Some(execution), _) => {
                        let mut buffers = lock(&execution.buffers);
                        buffers.error = Some(KernelError {
                            ename,
                            evalue,
                            traceback,
                        });
                        buffers.status = ExecuteStatus::Error;
                    }
                    (None, None) => {
                        // A protocol-level error without a cell id is runtime noise.
                        self.append_diagnostic(&format!("protocol error: {evalue}"));
                    }
                    (None, Some(_)) => {}
                }
            }
            Event::Done { id, fields } => {
                if let Some(waiter) = lock(&self.guarded).bash_activity_waiters.remove(&id) {
                    let _ = waiter.send(fields);
                    return;
                }
                // The factory bridge's lane shares the done routing: its
                // ids are fresh UUIDs, never a cell request id.
                if let Some(waiter) = lock(&self.guarded).factory_activity_waiters.remove(&id) {
                    let _ = waiter.send(fields);
                    return;
                }
                // The MCP status lane (the eager settle and the connections
                // view) resolves the same way: its ids are fresh UUIDs, so
                // the done event settles the listing without ever touching
                // the active execution's slot.
                if let Some(waiter) = lock(&self.guarded).mcp_status_waiters.remove(&id) {
                    let _ = waiter.send(fields);
                    return;
                }
                let status = fields
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let execution = lock(&self.guarded).active_execution(&id);
                if let Some(execution) = execution {
                    {
                        let mut buffers = lock(&execution.buffers);
                        buffers.done_fields = Some(fields.clone());
                        if status != "ok" && buffers.status == ExecuteStatus::Ok {
                            buffers.status = ExecuteStatus::Error;
                            // State requests report failures as a done reason
                            // without an error event.
                            if buffers.error.is_none() {
                                if let Some(reason) = fields.get("reason").and_then(Value::as_str) {
                                    buffers.error = Some(KernelError {
                                        ename: "KernelError".to_string(),
                                        evalue: reason.to_string(),
                                        traceback: Vec::new(),
                                    });
                                }
                            }
                        }
                    }
                    self.finish_active_execution(&execution);
                    return;
                }
                // A done outside the active execution settles its waiter.
                let waiter = lock(&self.guarded).pending_done_waiters.remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(());
                }
            }
        }
    }

    /// stdout/stderr events: attributed to the active execution when the id
    /// matches, otherwise buffered as background output.
    fn route_stream(&self, id: Option<&str>, stream: StreamName, text: &str) {
        let execution = id.and_then(|id| lock(&self.guarded).active_execution(id));
        let Some(execution) = execution else {
            // Unowned output (null id, or another cell's id): never merge it
            // into the active cell's streams; buffer it as background output.
            self.append_background_output(text);
            return;
        };
        let mut buffers = lock(&execution.buffers);
        match stream {
            StreamName::Stdout => buffers.stdout.push(text, execution.max_chars),
            StreamName::Stderr => buffers.stderr.push(text, execution.max_chars),
        }
        drop(buffers);
        let on_stream = lock(&execution.on_stream).clone();
        if let Some(on_stream) = on_stream {
            on_stream(text, stream);
        }
    }

    /// display events: diffs, attachments, sent agent messages, late or live.
    fn dispatch_display(&self, id: Option<&str>, data: &Value) {
        let execution = id.and_then(|id| lock(&self.guarded).active_execution(id));
        // A settled cell keeps receiving late agent messages via its handler.
        let Some(execution) = execution else {
            self.dispatch_late_sent_agent_message(id, data);
            return;
        };
        let settled = lock(&execution.buffers).settled;
        if settled && self.dispatch_late_sent_agent_message(id, data) {
            return;
        }
        let mut buffers = lock(&execution.buffers);
        if let Some(payload) = data.get(DIFF_DISPLAY_MIME) {
            if let Some(diff) = parse_diff_display(payload) {
                buffers.diffs.push(diff);
            }
        }
        match data
            .get(ATTACHMENT_DISPLAY_MIME)
            .and_then(parse_attachment_display)
        {
            Some(Err(_)) => {
                buffers.attachment_oversized = true;
                if !buffers.stderr.is_empty() {
                    buffers.stderr.push("\n", execution.max_chars);
                }
                buffers.stderr.push(
                    &format!(
                        "attachment dropped: exceeds {MAX_ATTACHMENT_DATA_CHARS} base64 chars"
                    ),
                    execution.max_chars,
                );
                buffers.status = ExecuteStatus::Error;
            }
            Some(Ok(attachment)) => buffers.attachments.push(attachment),
            None => {}
        }
        if let Some(payload) = data.get(AGENT_MESSAGE_DISPLAY_MIME) {
            if let Some(message) = parse_sent_agent_message(payload) {
                buffers.sent_agent_messages.push(message);
            }
        }
        if let Some(read) = data.get(TRANSCRIPT_READ_DISPLAY_MIME) {
            buffers.transcript_reads.push(read.clone());
        }
        if let Some(message) = data.get(INBOX_MESSAGE_DISPLAY_MIME) {
            buffers.inbox_messages.push(message.clone());
        }
        if let Some(payload) = data.get(BASH_COMMAND_DISPLAY_MIME) {
            if let (Some(command), Some(lines)) = (
                payload.get("command").and_then(Value::as_str),
                payload
                    .get("lines")
                    .and_then(Value::as_u64)
                    .and_then(|lines| usize::try_from(lines).ok()),
            ) {
                if let Some(bash) = buffers.bash_commands.as_mut() {
                    bash.count += 1;
                    bash.lines += lines;
                } else {
                    buffers.bash_commands = Some(KernelBashCommands {
                        first: command.to_string(),
                        count: 1,
                        lines,
                    });
                }
            }
        }
    }

    /// Unattributed stream text: attached to the newest running cell's
    /// background buffer, or held for the next cell when the kernel is idle.
    fn append_background_output(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let execution = lock(&self.guarded).active_executions.last().cloned();
        if let Some(execution) = execution {
            let mut buffers = lock(&execution.buffers);
            if buffers.background_output_chars >= MAX_BACKGROUND_OUTPUT_CHARS {
                buffers.background_output_truncated = true;
                return;
            }
            let ExecBuffers {
                background_output,
                background_output_truncated,
                background_output_chars,
                ..
            } = &mut *buffers;
            append_truncated(
                background_output,
                background_output_truncated,
                background_output_chars,
                text,
                MAX_BACKGROUND_OUTPUT_CHARS,
            );
            return;
        }
        let mut g = lock(&self.guarded);
        if g.pending_background_output_chars >= MAX_BACKGROUND_OUTPUT_CHARS {
            g.pending_background_output_truncated = true;
            return;
        }
        let Guarded {
            pending_background_output,
            pending_background_output_truncated,
            pending_background_output_chars,
            ..
        } = &mut *g;
        append_truncated(
            pending_background_output,
            pending_background_output_truncated,
            pending_background_output_chars,
            text,
            MAX_BACKGROUND_OUTPUT_CHARS,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::kernel::manager::{ActiveExecution, ReplKernelManager};
    use crate::kernel::shared::{
        BackgroundWorkSettledCallback, ExecuteOptions, KernelManagerOptions,
    };
    use crate::platform::process::Signal;
    use serde_json::json;

    #[test]
    fn teardown_resets_pending_background_count() {
        let manager = ReplKernelManager::new(KernelManagerOptions::default());
        manager
            .inner
            .append_background_output(&"é".repeat(MAX_BACKGROUND_OUTPUT_CHARS));
        manager.inner.cleanup_resources(Signal::Term);
        manager.inner.append_background_output("new🍁");
        let pending = lock(&manager.inner.guarded);
        assert_eq!(pending.pending_background_output, "new🍁");
        assert_eq!(pending.pending_background_output_chars, 4);
        assert!(!pending.pending_background_output_truncated);
    }

    /// Deliver one bash-activity display event into the manager (the
    /// kernel's activity track).
    fn deliver_activity(manager: &ReplKernelManager, activity: serde_json::Value) {
        let mut data = serde_json::Map::new();
        data.insert(BASH_ACTIVITY_DISPLAY_MIME.to_string(), activity);
        manager.inner.handle_event(Event::Display {
            id: None,
            data: Value::Object(data),
        });
    }

    /// One settlement counter wired as the manager's
    /// `on_background_work_settled` callback.
    fn settlement_counter() -> (Arc<AtomicUsize>, BackgroundWorkSettledCallback) {
        let fired = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fired);
        (
            fired,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn background_work_settlement_fires_once_and_ignores_malformed_releases() {
        let (fired, on_settled) = settlement_counter();
        let manager = ReplKernelManager::new(KernelManagerOptions {
            on_background_work_settled: Some(on_settled),
            ..Default::default()
        });
        let activity = json!({ "id": "a".repeat(32), "pid": 42, "active": true });
        deliver_activity(&manager, activity);
        assert!(manager.has_background_work());
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        // Malformed or mismatched releases never settle the track: a zero/negative pid, a missing
        // active flag, and an unknown id all leave the handle live.
        for release in [
            json!({ "id": "a".repeat(32), "pid": 0, "active": false }),
            json!({ "id": "a".repeat(32), "pid": -1, "active": false }),
            json!({ "id": "a".repeat(32), "pid": 42 }),
            json!({ "id": "b".repeat(32), "pid": 42, "active": false }),
            json!({ "id": "a".repeat(32), "pid": 7, "active": false }),
        ] {
            deliver_activity(&manager, release);
            assert!(manager.has_background_work());
            assert_eq!(fired.load(Ordering::SeqCst), 0);
        }
        manager.inner.handle_event(Event::Display {
            id: None,
            data: json!({ "application/vnd.prime-agent.diff+json": { "path": "p" } }),
        });
        assert!(manager.has_background_work());
        // The matching release settles the track exactly once.
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": false }),
        );
        assert!(!manager.has_background_work());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        // An already-empty track never re-fires, teardown included.
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": false }),
        );
        manager.inner.cleanup_resources(Signal::Term);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn inbox_message_displays_collect_into_the_owning_cell() {
        let manager = ReplKernelManager::new(KernelManagerOptions::default());
        let (result_tx, _result_rx) = tokio::sync::oneshot::channel();
        let execution = Arc::new(ActiveExecution {
            request_id: "cell-1".to_string(),
            started: std::time::Instant::now(),
            max_chars: 1_000,
            opts: ExecuteOptions::default(),
            on_stream: std::sync::Mutex::new(None),
            namespace_code: true,
            restores_namespace: false,
            buffers: std::sync::Mutex::new(ExecBuffers::default()),
            result_tx: std::sync::Mutex::new(Some(result_tx)),
            detached: std::sync::atomic::AtomicBool::new(false),
            stop_signal: crate::kernel::cancellation::AbortSignal::default(),
            settled_tx: tokio::sync::watch::channel(false).0,
        });
        lock(&manager.inner.guarded).active_executions = vec![Arc::clone(&execution)];
        let messages = [
            json!({ "id": "inbox-1", "class": "bash-done", "arrivedAtMs": 1, "text": "a", "meta": {} }),
            json!({ "id": "inbox-2", "class": "heartbeat", "arrivedAtMs": 2, "text": "b", "meta": {} }),
        ];
        for message in &messages {
            let mut data = serde_json::Map::new();
            data.insert(INBOX_MESSAGE_DISPLAY_MIME.to_string(), message.clone());
            manager.inner.handle_event(Event::Display {
                id: Some("cell-1".to_string()),
                data: Value::Object(data),
            });
        }
        assert_eq!(lock(&execution.buffers).inbox_messages, messages);
    }

    #[test]
    fn an_awaited_snapshot_marks_its_handle_and_releases_with_the_activity() {
        let manager = ReplKernelManager::new(KernelManagerOptions::default());
        let id = "c".repeat(32);
        deliver_activity(&manager, json!({ "id": id, "pid": 42, "active": true }));
        assert_eq!(manager.background_bash_handle_count(), 1);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);
        deliver_activity(
            &manager,
            json!({ "id": id, "pid": 42, "active": true, "awaitedSnapshot": true }),
        );
        assert_eq!(manager.background_bash_handle_count(), 1);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 1);
        deliver_activity(
            &manager,
            json!({ "id": id, "pid": 42, "active": true, "awaitedSnapshot": true }),
        );
        assert_eq!(manager.pending_awaited_bash_snapshots(), 1);
        deliver_activity(
            &manager,
            json!({ "id": "d".repeat(32), "pid": 43, "active": true }),
        );
        assert_eq!(manager.background_bash_handle_count(), 2);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 1);
        deliver_activity(&manager, json!({ "id": id, "pid": 42, "active": false }));
        assert_eq!(manager.background_bash_handle_count(), 1);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);
        deliver_activity(
            &manager,
            json!({ "id": "d".repeat(32), "pid": 43, "active": false }),
        );
        assert!(!manager.has_background_work());
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);
    }

    #[test]
    fn a_malformed_awaited_snapshot_flag_is_ignored_like_other_bad_frames() {
        let manager = ReplKernelManager::new(KernelManagerOptions::default());
        let id = "e".repeat(32);
        deliver_activity(
            &manager,
            json!({ "id": id, "pid": 42, "active": true, "awaitedSnapshot": "yes" }),
        );
        assert!(!manager.has_background_work());
        deliver_activity(
            &manager,
            json!({ "id": "f".repeat(32), "pid": 43, "active": true, "awaitedSnapshot": true }),
        );
        assert_eq!(manager.background_bash_handle_count(), 1);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 1);
    }

    #[test]
    fn teardown_with_live_handles_settles_once() {
        let (fired, on_settled) = settlement_counter();
        let manager = ReplKernelManager::new(KernelManagerOptions {
            on_background_work_settled: Some(on_settled),
            ..Default::default()
        });
        for (id, pid) in [("a", 42), ("b", 43)] {
            deliver_activity(
                &manager,
                json!({ "id": id.repeat(32), "pid": pid, "active": true }),
            );
        }
        assert!(manager.has_background_work());
        // Teardown kills the handles with the kernel, so owed continuations
        // waiting on them must hear the settlement once before it is lost.
        manager.inner.cleanup_resources(Signal::Term);
        assert!(!manager.has_background_work());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        // A second teardown over the already-empty track fires nothing.
        manager.inner.cleanup_resources(Signal::Kill);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panic_in_the_settlement_callback_neither_breaks_the_event_path_nor_the_teardown() {
        let manager = ReplKernelManager::new(KernelManagerOptions {
            on_background_work_settled: Some(Arc::new(|| panic!("settlement callback failed"))),
            ..Default::default()
        });
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": true }),
        );
        assert!(manager.has_background_work());
        // The settlement is recorded on the map either way; the callback's panic lands in the
        // diagnostics tail instead of unwinding.
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": false }),
        );
        assert!(!manager.has_background_work());
        deliver_activity(
            &manager,
            json!({ "id": "b".repeat(32), "pid": 43, "active": true }),
        );
        manager.inner.cleanup_resources(Signal::Term);
        assert!(manager
            .kernel_stderr()
            .contains("background work settled callback failed"));
    }

    #[tokio::test]
    async fn releasing_an_awaited_bash_snapshot_wakes_completion_waiters() {
        let pending =
            std::sync::Arc::new(crate::kernel::shared::PendingDetachedCompletions::default());
        let manager = ReplKernelManager::new(KernelManagerOptions {
            pending_detached_completions: Some(std::sync::Arc::clone(&pending)),
            ..Default::default()
        });
        let id = "a".repeat(32);
        deliver_activity(
            &manager,
            json!({ "id": id, "pid": 42, "active": true, "awaitedSnapshot": true }),
        );
        assert_eq!(manager.pending_awaited_bash_snapshots(), 1);

        let notified = pending.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        deliver_activity(&manager, json!({ "id": id, "pid": 42, "active": false }));
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("awaited bash release must wake completion barrier waiters");
    }

    #[tokio::test]
    async fn releasing_a_non_awaited_background_bash_handle_wakes_completion_waiters() {
        let pending =
            std::sync::Arc::new(crate::kernel::shared::PendingDetachedCompletions::default());
        let manager = ReplKernelManager::new(KernelManagerOptions {
            pending_detached_completions: Some(std::sync::Arc::clone(&pending)),
            ..Default::default()
        });
        let id = "b".repeat(32);
        deliver_activity(&manager, json!({ "id": id, "pid": 4242, "active": true }));
        assert_eq!(manager.background_bash_handle_count(), 1);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);

        let notified = pending.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        deliver_activity(&manager, json!({ "id": id, "pid": 4242, "active": false }));
        assert_eq!(manager.background_bash_handle_count(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("non-awaited background bash release must wake completion waiters");
    }

    #[tokio::test]
    async fn cleanup_resources_wakes_completion_waiters_for_non_awaited_bash_handles() {
        let pending =
            std::sync::Arc::new(crate::kernel::shared::PendingDetachedCompletions::default());
        let manager = ReplKernelManager::new(KernelManagerOptions {
            pending_detached_completions: Some(std::sync::Arc::clone(&pending)),
            ..Default::default()
        });
        let id = "c".repeat(32);
        deliver_activity(&manager, json!({ "id": id, "pid": 4343, "active": true }));
        assert_eq!(manager.background_bash_handle_count(), 1);

        let notified = pending.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        manager
            .inner
            .cleanup_resources(crate::platform::Signal::Term);
        assert_eq!(manager.background_bash_handle_count(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("cleanup_resources must wake completion waiters for non-awaited handles");
    }

    #[tokio::test]
    async fn mark_background_bash_handles_held_promotes_and_releases_cleanly() {
        let pending =
            std::sync::Arc::new(crate::kernel::shared::PendingDetachedCompletions::default());
        let manager = ReplKernelManager::new(KernelManagerOptions {
            pending_detached_completions: Some(std::sync::Arc::clone(&pending)),
            ..Default::default()
        });
        let id = "d".repeat(32);
        deliver_activity(&manager, json!({ "id": id, "pid": 4444, "active": true }));
        assert_eq!(manager.background_bash_handle_count(), 1);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);

        assert_eq!(manager.mark_background_bash_handles_held(), 1);
        assert_eq!(manager.mark_background_bash_handles_held(), 0);
        assert_eq!(manager.pending_awaited_bash_snapshots(), 1);

        let notified = pending.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        deliver_activity(&manager, json!({ "id": id, "pid": 4444, "active": false }));
        assert_eq!(manager.pending_awaited_bash_snapshots(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("promoted background bash handle release must wake waiters");
    }
}
