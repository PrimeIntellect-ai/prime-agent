use super::{
    anyhow, attach_client_capabilities, client_command_payload, client_route_timeout,
    command_active_session_id, json, oneshot, response_failure, response_line, response_success,
    spliced_client_line, streamed_attach_lines, wants_chunked, Arc, DaemonCommand, Outbound,
    Result, RouteAdmission, SnapshotPurpose, Supervisor, Value, WakeRoute, WorkerReply,
};

impl Supervisor {
    #[cfg(test)]
    pub(crate) async fn route_client_command(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: String,
        type_name: String,
        raw_out: Option<&tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>>,
    ) -> (Vec<Value>, bool) {
        self.route_client_command_ordered(
            command, client_id, attached, command_id, type_name, raw_out, None,
        )
        .await
    }

    // Separate inputs preserve the existing enqueue acknowledgment borrow boundary.
    #[allow(
        clippy::too_many_arguments,
        reason = "The ordered route retains distinct request and enqueue borrow lifetimes."
    )]
    pub(crate) async fn route_client_command_ordered(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: String,
        type_name: String,
        raw_out: Option<&tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>>,
        enqueue_done: Option<oneshot::Sender<()>>,
    ) -> (Vec<Value>, bool) {
        // Routing gate: the generic forward requires the `activeSessionId` field
        // (present-but-empty is an unknown session).
        let Some(selector) = command_active_session_id(command) else {
            return (
                vec![response_line(&response_failure(
                    Some(&command_id),
                    &type_name,
                    &format!("Supervisor cannot route daemon command: {type_name}"),
                    None,
                ))],
                false,
            );
        };
        let selector = selector.to_string();
        // The rebind target when the selector addresses a superseded id: the
        // routed command is rewritten to the current id.
        let mut rebound_to: Option<String> = None;
        let resident = if let Ok(resident) = self.registry.resolve(&selector).await {
            resident
        } else {
            // Spec §10.4: attach-by-durable-id at any time. A restore pass may still be
            // bringing the session up, so the command queues server-side behind it.
            self.await_restore_target(&selector).await;
            match self.registry.resolve(&selector).await {
                Ok(resident) => resident,
                Err(_) => {
                    // The stale-active-id rebind: the command never reached a worker, so
                    // routing once to the current resident delivers it exactly once.
                    if let Some(resident) = self.binding_target(&selector).await {
                        // A detach addressed to a superseded id has no worker to reach:
                        // forwarding it would drop the client's fresh attach, so retire
                        // the stale address here.
                        if matches!(command, DaemonCommand::Detach { .. }) {
                            attached.detach(&self.session_subscribers, &selector);
                            return (
                                vec![response_line(&response_success(
                                    Some(&command_id),
                                    &type_name,
                                    None,
                                ))],
                                false,
                            );
                        }
                        rebound_to =
                            Some(self.rebind_connection(&selector, &resident, attached).await);
                        resident
                    } else {
                        // The passivated-session surfaces (TS's
                        // whole-worker idle eviction: the worker is gone,
                        // the session file survives). A prompt-family
                        // command (or an attach) aimed at a session whose
                        // worker stopped resolves the SAVED session and
                        // wakes it (reuse a resident host, otherwise launch
                        // a fresh worker over the file — TS's tier-2
                        // relaunch); a delete's kill marker resolves the
                        // ledger edge and tombstones without a worker. A
                        // parent-directed rename must hydrate its target
                        // the same way (TS `renameAgentFamilySession`
                        // resolves through the hydrated target).
                        if matches!(
                            command,
                            DaemonCommand::Prompt { .. }
                                | DaemonCommand::PromptAndWait { .. }
                                | DaemonCommand::Steer { .. }
                                | DaemonCommand::FollowUp { .. }
                                | DaemonCommand::Attach { .. }
                                | DaemonCommand::Reattach { .. }
                                | DaemonCommand::Rename { .. }
                                | DaemonCommand::WaitForIdle { .. }
                        ) {
                            // An attaching client's telemetry opt-out rides the wake: the
                            // attach gate admits it only to a worker that kept the opt-out.
                            let telemetry_disabled = match command {
                                DaemonCommand::Attach {
                                    telemetry_disabled, ..
                                }
                                | DaemonCommand::Reattach {
                                    telemetry_disabled, ..
                                } => telemetry_disabled.filter(|disabled| *disabled),
                                _ => None,
                            };
                            match self.wake_saved_session(&selector, telemetry_disabled).await {
                                WakeRoute::Woken(resident) => {
                                    rebound_to = Some(
                                        self.rebind_connection(&selector, &resident, attached)
                                            .await,
                                    );
                                    resident
                                }
                                WakeRoute::Fallthrough(message) => {
                                    return (
                                        vec![response_line(&response_failure(
                                            Some(&command_id),
                                            &type_name,
                                            &message,
                                            None,
                                        ))],
                                        false,
                                    );
                                }
                            }
                        } else if let DaemonCommand::GetSessionMessages {
                            start,
                            limit,
                            roles,
                            session_file: Some(session_file),
                            ..
                        } = command
                        {
                            // A family member's read of a session no worker holds (a
                            // passivated child): a read-only open of its file, never a wake.
                            let response =
                                match saved_session_messages(session_file, *start, *limit, roles)
                                    .await
                                {
                                    Ok(data) => {
                                        response_success(Some(&command_id), &type_name, Some(data))
                                    }
                                    Err(error) => response_failure(
                                        Some(&command_id),
                                        &type_name,
                                        &format!("{error:#}"),
                                        None,
                                    ),
                                };
                            return (vec![response_line(&response)], false);
                        } else if let DaemonCommand::Kill { rest, .. } = command {
                            if let Some(reason) = rest
                                .get("rlmLedgerDelete")
                                .and_then(Value::as_str)
                                .and_then(crate::rlm_ledger::RlmLedgerDeleteReason::from_wire)
                            {
                                // The delete of a stopped child: no worker to kill — the ledger
                                // tombstone IS the deletion boundary.
                                let child_id = rest
                                    .get("rlmChildId")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                match self
                                    .tombstone_saved_rlm_child(
                                        &selector,
                                        child_id.as_deref(),
                                        reason,
                                    )
                                    .await
                                {
                                    Ok(()) => {
                                        return (
                                            vec![response_line(&response_success(
                                                Some(&command_id),
                                                &type_name,
                                                None,
                                            ))],
                                            false,
                                        );
                                    }
                                    Err(error) => {
                                        return (
                                            vec![response_line(&response_failure(
                                                Some(&command_id),
                                                &type_name,
                                                &format!(
                                                    "Failed to delete RLM subagent: {error:#}"
                                                ),
                                                None,
                                            ))],
                                            false,
                                        );
                                    }
                                }
                            }
                            // No delete marker: a kill of a stopped session stays the plain
                            // unknown-session error — nothing to kill.
                            let message = self
                                .restore_failure_for(&selector)
                                .unwrap_or_else(|| format!("Unknown active session: {selector}"));
                            return (
                                vec![response_line(&response_failure(
                                    Some(&command_id),
                                    &type_name,
                                    &message,
                                    None,
                                ))],
                                false,
                            );
                        } else {
                            let message = self
                                .restore_failure_for(&selector)
                                .unwrap_or_else(|| format!("Unknown active session: {selector}"));
                            return (
                                vec![response_line(&response_failure(
                                    Some(&command_id),
                                    &type_name,
                                    &message,
                                    None,
                                ))],
                                false,
                            );
                        }
                    }
                }
            }
        };
        // The plain-kill gate (TS `isRootKill`): the `rlmCloseReason` marker is a child-close
        // cascade, not a root kill. Only the plain kill tombstones and finalizes BEFORE the
        // worker is told, so a mid-stop death adopts the tombstone.
        let plain_kill = match command {
            DaemonCommand::Kill { rest, .. } => {
                let no_marker = !rest.contains_key("rlmCloseReason");
                let target_depth = resident
                    .descriptor
                    .lock()
                    .await
                    .create_command
                    .rest
                    .get("rlmDepth")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                no_marker || target_depth == 0
            }
            _ => false,
        };
        if plain_kill {
            if let Err(error) = self.persist_stop_tombstone(&resident).await {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        &format!("Failed to persist the session stop: {error:#}"),
                        None,
                    ))],
                    false,
                );
            }
        }
        // A delete's deletion boundary persists BEFORE the teardown: a failed tombstone is
        // a failed, retryable deletion; a plain stop must not tombstone the child.
        if let DaemonCommand::Kill { rest, .. } = command {
            if let Some(reason) = rest
                .get("rlmLedgerDelete")
                .and_then(Value::as_str)
                .and_then(crate::rlm_ledger::RlmLedgerDeleteReason::from_wire)
            {
                let child_id = rest
                    .get("rlmChildId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Err(error) = self
                    .tombstone_rlm_child(&resident, child_id.as_deref(), reason)
                    .await
                {
                    return (
                        vec![response_line(&response_failure(
                            Some(&command_id),
                            &type_name,
                            &format!("Failed to delete RLM subagent: {error:#}"),
                            None,
                        ))],
                        false,
                    );
                }
                // A dead worker can never answer the kill: a routed kill would fail (not
                // connected) after the stop already ran. The tombstone stands, so the stop
                // completes without a handshake and the delete succeeds.
                let (pid, start_id) = {
                    let descriptor = resident.descriptor.lock().await;
                    (descriptor.pid, descriptor.process_start_id.clone())
                };
                if crate::supervisor::worker_lifecycle::worker_process_gone(pid, start_id).await {
                    let child_descriptor = resident.descriptor.lock().await.clone();
                    let _ = self.finish_plain_kill_stop(&resident, rest).await;
                    if (!rest.contains_key("rlmLedgerDelete")
                        && !rest.contains_key("rlmCloseReason")
                        && !rest.contains_key("rlmParentOwnedKill"))
                    {
                        self.notify_parent_of_child_termination(
                            &child_descriptor,
                            "exited",
                            "Child worker stopped externally".to_string(),
                            true,
                        )
                        .await;
                    }
                    return (
                        vec![response_line(&response_success(
                            Some(&command_id),
                            &type_name,
                            None,
                        ))],
                        false,
                    );
                }
            }
        }
        // The scoped idle cancel must reach a worker that reads the
        // scope: an older worker answers EVERY abort with the full
        // queue-suspending abort, so forwarding would mutate true-idle
        // queues. Refuse at the routing boundary — the serving worker's
        // own `worker_auth` advertisement is the only gate that matters
        // (the supervisor's own hello is not evidence about the adopted
        // worker's binary); never fall back to the plain abort.
        if let DaemonCommand::Abort { scope: Some(_), .. } = command {
            if !resident
                .background_cell_abort_capable
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        "this session's worker does not support scoped aborts",
                        None,
                    ))],
                    false,
                );
            }
        }
        if let DaemonCommand::Attach {
            telemetry_disabled: Some(true),
            ..
        }
        | DaemonCommand::Reattach {
            telemetry_disabled: Some(true),
            ..
        } = command
        {
            let worker_disabled = {
                let descriptor = resident.descriptor.lock().await;
                descriptor.telemetry_disabled
            };
            if worker_disabled != Some(true) {
                // A telemetry-disabled client may not attach to a worker with telemetry enabled.
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        "Cannot attach to this active agent while telemetry is disabled for the current invocation. Stop the agent and retry so it can restart without telemetry.",
                        None,
                    ))],
                    false,
                );
            }
        }
        let timeout = client_route_timeout(command);
        let (worker_command, mut payload) = match client_command_payload(command, client_id) {
            Ok(payload) => payload,
            Err(error) => {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        &error.to_string(),
                        None,
                    ))],
                    false,
                )
            }
        };
        // A rebind retargets the routed frame (the worker does not know the
        // superseded id); a rebound reattach routes as the worker's attach.
        let mut worker_command = worker_command;
        if let Some(current) = &rebound_to {
            if let Some(object) = payload.as_object_mut() {
                object.insert("activeSessionId".to_string(), json!(current));
            }
            if worker_command == "reattach" {
                worker_command = "attach";
            }
        }
        // `Kill` is the one client command with a durable pre-route side effect (its stop
        // tombstone), so it rides the never-refused control admission.
        let admission = match command {
            DaemonCommand::Kill { .. } => RouteAdmission::SupervisorInternal,
            _ => RouteAdmission::ClientRequest,
        };
        // TS daemon-supervisor's `routeClientCommand` wraps the live
        // `rename`/`set_session_name` forward in the name-reservation
        // ladder: name uniqueness is daemon-owned, so a session worker's
        // own rename can never mint a duplicate sibling name.
        let response = match command {
            DaemonCommand::Rename { name, .. } | DaemonCommand::SetSessionName { name, .. } => {
                match self.live_session_name_scope(&resident.worker_id, name.trim().to_string()) {
                    Ok(scope) => self
                        .with_session_name_reservation(&scope, async {
                            let reply = self
                                .route_command_ready_ordered(
                                    &resident,
                                    worker_command,
                                    payload,
                                    timeout,
                                    admission,
                                    enqueue_done,
                                )
                                .await?;
                            let response = reply.typed()?;
                            if response.success {
                                self.apply_live_rename_summary(
                                    &resident.worker_id,
                                    &response,
                                    name,
                                );
                            }
                            Ok(WorkerReply::Typed(response))
                        })
                        .await
                        .unwrap_or_else(|error| Err(anyhow!(error))),
                    Err(error) => Err(anyhow!(error)),
                }
            }
            _ => {
                self.route_command_ready_ordered(
                    &resident,
                    worker_command,
                    payload,
                    timeout,
                    admission,
                    enqueue_done,
                )
                .await
            }
        };
        // The byte relay: a routed response the supervisor neither edits nor
        // inspects goes to the client as the worker's own payload bytes with
        // the client's command id spliced in front. The worker serializes
        // `response_line` (id absent), so its payload opens with
        // `"type":"response"` and the splice reproduces the exact line the
        // typed path would - without the parse, the per-key clone walk of
        // `from_value`, the `response_line` deep clone, and the re-serialize.
        // The typed path stays for every response this arm edits or reads
        // beyond the frame header's hints: the chunked-snapshot attach
        // clients, a rebound reattach (command echo rewrite), and the
        // small-payload bookkeeping commands (detach, kill, rename,
        // set_session_name, the promote-owned catalog forms). An
        // attach-family relay also needs the frame header's
        // success/activeSessionId hints for the
        // supervisor's own bookkeeping; a hint-less one falls back to the
        // typed parse so the bookkeeping never silently changes shape.
        let client_wants_chunked = match command {
            DaemonCommand::Attach { capabilities, .. }
            | DaemonCommand::Reattach { capabilities, .. } => {
                wants_chunked(&attach_client_capabilities(capabilities.as_deref()))
            }
            _ => false,
        };
        let attach_family = matches!(
            command,
            DaemonCommand::Attach { .. } | DaemonCommand::Reattach { .. }
        );
        let typed_needed = rebound_to.is_some()
            || client_wants_chunked
            || matches!(
                command,
                DaemonCommand::Detach { .. }
                    | DaemonCommand::Kill { .. }
                    | DaemonCommand::Rename { .. }
                    | DaemonCommand::SetSessionName { .. }
                    | DaemonCommand::RenameSavedSession { .. }
                    | DaemonCommand::CronAdd {
                        promote_owned_session: Some(true),
                        ..
                    }
                    | DaemonCommand::HeartbeatSet {
                        promote_owned_session: Some(true),
                        ..
                    }
            );
        let splice = match response.as_ref() {
            Ok(reply) if raw_out.is_some() => {
                // Only the response_line shape splices: prepending the id reproduces the
                // typed path's key order exactly.
                let has_payload = reply
                    .relayed_payload()
                    .is_some_and(|payload| payload.starts_with(b"{\"type\":\"response\""));
                let hints_present = !attach_family
                    || (reply.relayed_success().is_some()
                        && reply.relayed_active_session_id().is_some());
                has_payload && hints_present && !typed_needed
            }
            // No raw queue or a typed-only command: the typed path below.
            _ => false,
        };
        if splice {
            let Ok(reply) = response.as_ref() else {
                unreachable!("the splice arm only runs on an Ok reply")
            };
            let success = reply.relayed_success();
            let payload = reply.relayed_payload().unwrap_or_default();
            if success == Some(true) && attach_family {
                let active_id = reply
                    .relayed_active_session_id()
                    .map_or_else(|| resident.worker_id.clone(), str::to_string);
                self.note_daemon_event(
                    if matches!(command, DaemonCommand::Reattach { .. }) {
                        "reattach"
                    } else {
                        "attach"
                    },
                    None,
                );
                let (session_id, session_file) = {
                    let descriptor = resident.descriptor.lock().await;
                    (
                        descriptor.root_session_id.clone(),
                        descriptor.session_file.clone(),
                    )
                };
                self.record_session_binding(
                    &active_id,
                    session_id.as_deref(),
                    session_file.as_deref(),
                );
                attached.attach(&self.session_subscribers, &active_id);
            }
            let line = spliced_client_line(&command_id, payload);
            if let Some(raw_out) = raw_out {
                let _ = raw_out.send((vec![Outbound::Raw(line)], false)).await;
            }
            return (Vec::new(), false);
        }

        match response {
            Ok(reply) => {
                let mut response = reply.typed().unwrap_or_else(|_| {
                    response_failure(
                        Some(&command_id),
                        &type_name,
                        "invalid worker response",
                        None,
                    )
                });
                // Worker replies carry no client request id; clients match
                // responses by the id they sent, so stamp it back here.
                response.id = Some(command_id.clone());
                // A rebound reattach routed as the worker's attach still
                // answers as the command the client sent.
                if rebound_to.is_some() && type_name == "reattach" {
                    response.command = type_name.clone();
                }
                if let DaemonCommand::Attach { capabilities, .. }
                | DaemonCommand::Reattach { capabilities, .. } = command
                {
                    if response.success {
                        if let Some(data) = response.data.as_mut() {
                            let active_id = data
                                .get("activeSessionId")
                                .and_then(Value::as_str)
                                .map_or_else(|| resident.worker_id.clone(), str::to_string);
                            self.note_daemon_event(
                                if matches!(command, DaemonCommand::Reattach { .. }) {
                                    "reattach"
                                } else {
                                    "attach"
                                },
                                None,
                            );
                            // The binding table learns the id the worker reports (a durable-id or
                            // file-stem attach resolves to the worker's current id).
                            let (session_id, session_file) = {
                                let descriptor = resident.descriptor.lock().await;
                                (
                                    descriptor.root_session_id.clone(),
                                    descriptor.session_file.clone(),
                                )
                            };
                            self.record_session_binding(
                                &active_id,
                                session_id.as_deref(),
                                session_file.as_deref(),
                            );
                            attached.attach(&self.session_subscribers, &active_id);
                            // The client's own capability set, not the supervisor's, is echoed in
                            // the attach result.
                            let client_capabilities =
                                attach_client_capabilities(capabilities.as_deref());
                            if let Some(client) = data.get_mut("client") {
                                client["capabilities"] = json!(client_capabilities);
                            }
                            if wants_chunked(&client_capabilities) {
                                let purpose = if matches!(command, DaemonCommand::Reattach { .. }) {
                                    SnapshotPurpose::Replacement
                                } else {
                                    SnapshotPurpose::Attach
                                };
                                return streamed_attach_lines(response, &active_id, purpose);
                            }
                            return (vec![response_line(&response)], false);
                        }
                    }
                    return (vec![response_line(&response)], false);
                }
                if let DaemonCommand::Detach { .. } = command {
                    if response.success {
                        self.note_daemon_event("detach", None);
                        // The retire removes the RESIDENT's active id — the id the attached list
                        // actually holds (the selector may be a durable-id alias). The registry
                        // entry goes first: delivery stops at the detach instant.
                        attached.detach(&self.session_subscribers, &resident.worker_id);
                    }
                }
                if let DaemonCommand::Kill { rest, .. } = command {
                    // TS's root-kill `finally`: the stop completes on a rejected or timed-out
                    // forward too; the marker-carrying child closes keep the success gate.
                    if plain_kill {
                        let child_descriptor = resident.descriptor.lock().await.clone();
                        let _ = self.finish_plain_kill_stop(&resident, rest).await;
                        if (!rest.contains_key("rlmLedgerDelete")
                            && !rest.contains_key("rlmCloseReason")
                            && !rest.contains_key("rlmParentOwnedKill"))
                        {
                            self.notify_parent_of_child_termination(
                                &child_descriptor,
                                "exited",
                                "Child worker stopped externally".to_string(),
                                true,
                            )
                            .await;
                        }
                    } else if response.success {
                        // A cascade-stop failure is observable (logged) instead of silently
                        // skipping the retire/registry/passivation tail.
                        if let Err(error) = self.stop_worker(&resident).await {
                            self.log_line(&format!(
                                "session worker {} stop after kill failed: {error:#}; the tombstoned descriptor holds the stop for the next boot",
                                resident.worker_id
                            ));
                        }
                    }
                }
                if let DaemonCommand::RenameSavedSession {
                    session_path, name, ..
                } = command
                {
                    self.apply_rename_saved_session_roster_update(
                        &resident.worker_id,
                        session_path,
                        name.trim(),
                        &mut response,
                    );
                }
                if let DaemonCommand::Rename { name, .. }
                | DaemonCommand::SetSessionName { name, .. } = command
                {
                    // A subagent rename is durable in the ledger, so the
                    // passive roster keeps the new name after passivation.
                    // The TS worker appends it in `applyStateSessionName`
                    // for both commands; the Rust port keeps the one
                    // supervisor-side block.
                    if response.success {
                        let descriptor = resident.descriptor.lock().await;
                        let is_child = descriptor
                            .create_command
                            .rest
                            .get("rlmDepth")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            >= 1;
                        let session_file = descriptor.session_file.clone();
                        drop(descriptor);
                        if is_child {
                            if let Some(session_file) = session_file {
                                if let Ok(ledger) = self.rlm_spawn_ledger_for(None).await {
                                    if let Err(error) =
                                        ledger.append_rename_by_child_path(&session_file, name)
                                    {
                                        self.log_line(&format!(
                                            "failed to append RLM ledger rename: {error:#}"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                (vec![response_line(&response)], false)
            }
            Err(error) => {
                // TS's root-kill `finally` runs its stop on a thrown forward as well, so the
                // lease cannot outlive the command; child closes keep the plain forward.
                // When the worker disconnected or exited mid-kill and the plain-kill stop
                // completed cleanly, the target session is stopped, retired, and finalized:
                // answer success instead of surfacing the dead worker's route failure (parity
                // with the pre-route gone-worker fast path above).
                if plain_kill {
                    if let DaemonCommand::Kill { rest, .. } = command {
                        let (pid, start_id) = {
                            let descriptor = resident.descriptor.lock().await;
                            (descriptor.pid, descriptor.process_start_id.clone())
                        };
                        let child_descriptor = resident.descriptor.lock().await.clone();
                        let worker_already_gone =
                            crate::supervisor::worker_lifecycle::worker_process_gone(pid, start_id)
                                .await;
                        let stopped = self.finish_plain_kill_stop(&resident, rest).await;
                        if (stopped || worker_already_gone)
                            && (!rest.contains_key("rlmLedgerDelete")
                                && !rest.contains_key("rlmCloseReason")
                                && !rest.contains_key("rlmParentOwnedKill"))
                        {
                            self.notify_parent_of_child_termination(
                                &child_descriptor,
                                "exited",
                                "Child worker stopped externally".to_string(),
                                true,
                            )
                            .await;
                        }
                        if worker_already_gone && stopped {
                            return (
                                vec![response_line(&response_success(
                                    Some(&command_id),
                                    &type_name,
                                    None,
                                ))],
                                false,
                            );
                        }
                    }
                }
                (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        &error.to_string(),
                        None,
                    ))],
                    false,
                )
            }
        }
    }
}

/// `get_session_messages` over a session file no worker holds; the file I/O runs off
/// the async runtime.
async fn saved_session_messages(
    session_file: &str,
    start: i64,
    limit: u64,
    roles: &[String],
) -> Result<Value> {
    let query = crate::session_store::SessionMessagesQuery::new(start, limit, roles)?;
    let path = std::path::PathBuf::from(session_file);
    let slice = tokio::task::spawn_blocking(move || query.read_file(&path)).await??;
    Ok(slice.into_reply())
}
