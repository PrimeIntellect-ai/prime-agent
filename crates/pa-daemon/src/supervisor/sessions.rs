//! The saved-session surfaces: the `list`/`list_saved_sessions`/`create`
//! handlers, the stale-id binding and rebind seam, and the saved-row
//! builders.
use super::{
    anyhow, bail, join_all, json, mpsc, name_unavailable_error, paths, reservation_key,
    response_failure, response_line, response_success, subscribers, Arc, DaemonCommand,
    DaemonResponse, DaemonSessionLifecycle, NameScope, Outbound, Path, PathBuf, ResidentWorker,
    Result, RosterFamilySeedOwner, RouteAdmission, Supervisor, Value, ROUTE_TIMEOUT_MS,
    SUMMARY_TIMEOUT_MS,
};

/// One spawn-name reservation held across a fresh-launch create (TS #2396): the only
/// cross-create serializer for a same-name admission.
struct CreateNameReservation {
    supervisor: Arc<Supervisor>,
    key: String,
}

impl Drop for CreateNameReservation {
    fn drop(&mut self) {
        self.supervisor
            .pending_session_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl Supervisor {
    /// Record one session binding (the stale-id rebind table). A supersede notifies the
    /// attached clients through the `session_binding` event, so they re-attach.
    pub(super) fn record_session_binding(
        &self,
        active_session_id: &str,
        session_id: Option<&str>,
        session_file: Option<&str>,
    ) {
        if let Some((previous_ids, binding)) =
            self.session_bindings
                .record(active_session_id, session_id, session_file)
        {
            for previous in previous_ids {
                self.log_line(&format!(
                    "session binding superseded: {previous} -> {} (file {:?})",
                    binding.active_session_id, binding.session_file
                ));
                let event = json!({
                    "type": "session_binding",
                    "previousActiveSessionId": previous,
                    "activeSessionId": binding.active_session_id,
                    "sessionId": binding.session_id,
                    "sessionFile": binding.session_file,
                });
                self.publish_session_event(&previous, &std::sync::Arc::new(event));
            }
        }
    }

    /// Retarget one connection at a session's current resident after its selector was
    /// superseded: the connection keeps its prior attached-ness, and a previously-attached
    /// client is told where it now points. A Detach never reaches the rebind.
    pub(crate) async fn rebind_connection(
        &self,
        selector: &str,
        resident: &Arc<ResidentWorker>,
        attached: &Arc<subscribers::ClientSubscriptions>,
    ) -> String {
        let current = resident.worker_id.clone();
        self.log_line(&format!(
            "rebinding stale session id {selector} -> {current}"
        ));
        self.note_daemon_event("session_rebound", None);
        let was_attached = attached.rebind(&self.session_subscribers, selector, &current);
        if was_attached {
            let (session_id, session_file) = {
                let descriptor = resident.descriptor.lock().await;
                (
                    descriptor.root_session_id.clone(),
                    descriptor.session_file.clone(),
                )
            };
            self.publish_session_event(
                &current,
                &std::sync::Arc::new(json!({
                    "type": "session_binding",
                    "previousActiveSessionId": selector,
                    "activeSessionId": current,
                    "sessionId": session_id,
                    "sessionFile": session_file,
                })),
            );
        }
        current
    }

    /// The current resident a superseded selector rebinds to: the binding table maps the
    /// selector to its durable identity, the registry holds its resident. `None` keeps the
    /// unknown-selector failure.
    pub(crate) async fn binding_target(&self, selector: &str) -> Option<Arc<ResidentWorker>> {
        let binding = self.session_bindings.binding_for(selector)?;
        // A binding without a session id identifies no durable session: its create
        // never completed, and whatever later owns the file path is a different
        // session — rebinding into it is the foreign-session hazard.
        let binding_session_id = binding.session_id.as_deref()?.to_string();
        let session_file = binding.session_file.as_deref()?.to_string();
        let resident = self.registry.find_by_session_file(&session_file).await?;
        // The resident must BE the binding's session, not merely hold its file: a
        // reused path must not let one session's stale ids rebind into the
        // different session that now owns the path.
        let resident_session = resident.descriptor.lock().await.root_session_id.clone();
        if resident_session.as_deref() != Some(binding_session_id.as_str()) {
            return None;
        }
        // Only a connected resident rebinds: one mid-teardown would answer the
        // not-connected error instead of the unknown-session failure the client can act on.
        if !resident.route_state().connected {
            return None;
        }
        // Only a session-ready resident rebinds: a replacement's command channel exists
        // before its create replay finishes, so a mid-replay route would bounce off the
        // created gate.
        if !resident.route_state().session_ready {
            return None;
        }
        Some(resident)
    }

    /// `list_saved_sessions`: stream `session_list_item`/`session_list_progress` events,
    /// then a final response with the walked rows, the files left after them
    /// (`remaining`), and the `nextCursor` that resumes the walk.
    ///
    /// Cold-start scans serve roots from the compact catalog-index sidecar
    /// (`<sessions_dir>/catalog-index.json`): an index hit stamps the cached
    /// display fields and `usage`/`totalUsage` with ZERO child-file opens.
    /// `include_passive_children: Some(false)` suppresses the passive-child
    /// walk entirely - roots stream with the `descendantCount` field, and
    /// the TUI pulls a family's children lazily by resending the command
    /// with `root_session_file` set.
    pub(super) async fn handle_saved_session_list(
        self: &Arc<Self>,
        command: &DaemonCommand,
        command_id: &str,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
    ) -> Vec<Value> {
        let DaemonCommand::ListSavedSessions {
            cwd,
            session_dir,
            active_session_id,
            scope,
            limit,
            cursor,
            include_passive_children,
            root_session_file,
            ..
        } = command
        else {
            return Vec::new();
        };
        // Session-addressed form: use the live worker's cwd and session dir.
        let (cwd, session_dir) = if let Some(active_session_id) = active_session_id {
            let resident = self.registry.get(active_session_id).await;
            match resident {
                Some(resident) => {
                    let descriptor = resident.descriptor.lock().await;
                    let cwd = descriptor
                        .create_command
                        .rest
                        .get("cwd")
                        .and_then(Value::as_str)
                        .unwrap_or("/")
                        .to_string();
                    let session_dir = descriptor
                        .create_command
                        .rest
                        .get("sessionDir")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    (cwd, session_dir)
                }
                None => {
                    return vec![response_line(&response_failure(
                        Some(command_id),
                        "list_saved_sessions",
                        &format!("Unknown active session: {active_session_id}"),
                        None,
                    ))];
                }
            }
        } else {
            let Some(cwd) = cwd else {
                // The TS supervisor runs Node's path.resolve on the
                // missing cwd; reproduce the observable error string.
                return vec![response_line(&response_failure(
                    Some(command_id),
                    "list_saved_sessions",
                    "The \"paths[0]\" property must be of type string, got undefined",
                    None,
                ))];
            };
            (cwd.clone(), session_dir.clone())
        };
        let dir = match session_dir.as_deref() {
            Some(dir) => crate::paths::expand_tilde(dir),
            None => crate::paths::sessions_dir(&self.options.agent_dir),
        };
        let dir = match dir {
            Ok(dir) => dir,
            Err(error) => {
                return vec![response_line(&response_failure(
                    Some(command_id),
                    "list_saved_sessions",
                    &error.to_string(),
                    None,
                ))];
            }
        };
        let scope_current = scope.as_str() == Some("current");
        // The passive-child merge is default-on for backwards compatibility
        // (CLI `sessions --all --json` and older TUIs expect them in-band);
        // `Some(false)` from the TUI's initial Agents-view open skips the
        // walk and lets the TUI fetch each family on expand.
        let include_passive = include_passive_children.unwrap_or(true);
        let ledger = match self.rlm_spawn_ledger_for(session_dir.as_deref()).await {
            Ok(ledger) => ledger,
            Err(error) => {
                return vec![response_line(&response_failure(
                    Some(command_id),
                    "list_saved_sessions",
                    &error.to_string(),
                    None,
                ))];
            }
        };

        // Targeted family fetch: no root scan, just the passive descendants
        // of one root (the TUI's lazy-expand and search paths). The family
        // walk still runs on the blocking pool so a deep family never
        // head-of-lines a runtime worker.
        if let Some(root_file) = root_session_file.as_deref() {
            return self
                .handle_targeted_family_fetch(
                    command_id,
                    active_session_id.as_deref(),
                    &dir,
                    root_file,
                    scope_current,
                    &cwd,
                    &ledger,
                    stream,
                )
                .await;
        }

        let stream_rows = stream.clone();
        let scan_command_id = command_id.to_string();
        let scan_active_session_id = active_session_id.clone();
        let scan_cwd = cwd.clone();
        let scan_dir = dir.clone();
        let agent_dir = self.options.agent_dir.clone();
        let cursor = cursor.clone();
        let limit = limit.map(|limit| limit as usize);
        let scan_ledger = Arc::clone(&ledger);
        let scan_usage = Arc::clone(&self.usage_ledger);
        let scan_reconciled = Arc::clone(&self.reconciled_families);
        let scan = tokio::task::spawn_blocking(move || {
            let persistent_shells =
                crate::persistent_shells::live_shell_rows_by_session(&agent_dir);
            let models = crate::state_getters::worker_model_registry(&agent_dir);
            let factory_lane = crate::factory_activity::factory_lane_enabled(&agent_dir);
            let descendant_counts = scan_ledger
                .visible_descendant_count_index()
                .unwrap_or_default();
            let mut factory_specs = std::collections::HashMap::new();
            let mut file_total = 0usize;
            let listing = crate::session_scan::list_sessions_with_catalog(
                &scan_dir,
                cursor.as_deref(),
                limit,
                |index, total, info, spend| {
                    file_total = total;
                    if scope_current && info.cwd != scan_cwd {
                        return true;
                    }
                    if factory_lane {
                        count_factory_specs(info, &mut factory_specs);
                    }
                    let effective =
                        effective_root_spend(&scan_usage, &scan_reconciled, &info.path, spend);
                    let mut row = saved_session_row_with_spend(
                        info,
                        &persistent_shells,
                        &factory_specs,
                        &models,
                        &effective,
                    );
                    // Only root rows carry `descendantCount`: passive
                    // children stamp their own, and a GOLDEN row's shape
                    // stays stable on non-root entries.
                    if info.parent_session_path.is_none() {
                        if let Some(object) = row.as_object_mut() {
                            let count = descendant_counts.count_for(&info.path);
                            object.insert("descendantCount".to_string(), json!(count));
                        }
                    }
                    let mut item = json!({
                        "id": scan_command_id,
                        "type": "session_list_item",
                        "command": "list_saved_sessions",
                        "session": row,
                    });
                    if let Some(active_session_id) = scan_active_session_id.as_deref() {
                        item["activeSessionId"] = json!(active_session_id);
                    }
                    let mut progress = json!({
                        "id": scan_command_id,
                        "type": "session_list_progress",
                        "command": "list_saved_sessions",
                        "loaded": index + 1,
                        "total": total,
                    });
                    if let Some(active_session_id) = scan_active_session_id.as_deref() {
                        progress["activeSessionId"] = json!(active_session_id);
                    }
                    let mut bundle = (vec![Outbound::Line(item), Outbound::Line(progress)], false);
                    loop {
                        match stream_rows.try_send(bundle) {
                            Ok(()) => break true,
                            Err(mpsc::error::TrySendError::Full((mut unsent, stopped))) => {
                                if unsent.len() > 1 {
                                    unsent.pop();
                                    bundle = (unsent, stopped);
                                    continue;
                                }
                                break true;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break false,
                        }
                    }
                },
            );
            (
                listing,
                file_total,
                persistent_shells,
                factory_specs,
                factory_lane,
                models,
                descendant_counts,
            )
        });
        let (
            listing,
            file_total,
            persistent_shells,
            mut factory_specs,
            factory_lane,
            models,
            descendant_counts,
        ) = match scan.await {
            Ok(scanned) => scanned,
            Err(error) => {
                return vec![response_line(&response_failure(
                    Some(command_id),
                    "list_saved_sessions",
                    &format!("the saved-session scan failed: {error}"),
                    None,
                ))];
            }
        };
        pa_types::memory_release::trim_freed_heap();
        let crate::session_scan::CatalogListingPage {
            page,
            catalog,
            updated_entries,
            names_seen,
            walk_covers_full_snapshot,
        } = listing;
        let crate::session_scan::SessionPage {
            mut infos,
            remaining,
            next_cursor,
        } = page;
        if scope_current {
            infos.retain(|info| info.cwd == cwd);
        }
        // Keep the catalog in scope: the terminal rebuild below reads
        // each root's cached spend from it (so a cold daemon's
        // unreconciled ledger never overwrites the stream's cached
        // `totalUsage`). The sidecar save and the background reconcile
        // both run under the catalog I/O lock so a concurrent request
        // and a reconcile update never clobber each other.
        let catalog_shared = Arc::new(catalog);
        if include_passive {
            let mut roots: Vec<crate::rlm_roster::RosterWalkRoot> = infos
                .iter()
                .map(|info| crate::rlm_roster::RosterWalkRoot {
                    session_file: info.path.clone(),
                    active_session_id: None,
                })
                .collect();
            for resident in self.registry.list().await {
                let descriptor = resident.descriptor.lock().await;
                if let Some(session_file) = &descriptor.session_file {
                    roots.push(crate::rlm_roster::RosterWalkRoot {
                        session_file: crate::lease::canonical_session_path(Path::new(session_file)),
                        active_session_id: Some(descriptor.root_active_session_id.clone()),
                    });
                }
            }
            // Reconcile walked root families synchronously before stamping
            // passive-child rows so every descendant (including grandchildren
            // and children under resident intermediates) reports exact rolled-up
            // ledger spend. Root-only cold opens (`include_passive == false`)
            // keep reconciliation off the critical path in the branch below.
            let family_roots: Vec<PathBuf> =
                roots.iter().map(|root| root.session_file.clone()).collect();
            self.persist_catalog_deltas(
                &dir,
                updated_entries,
                &names_seen,
                walk_covers_full_snapshot,
                &family_roots,
            )
            .await;
            self.reconcile_families_now(&dir, family_roots, true).await;
            let ledger_for_walk = Arc::clone(&ledger);
            let walk = tokio::task::spawn_blocking(move || {
                crate::rlm_roster::walk_passive_rlm_children(&ledger_for_walk, &roots)
            })
            .await
            .unwrap_or_else(|error| Err(error.into()));
            let passive = match walk {
                Ok(children) => children,
                Err(error) => {
                    self.log_line(&format!(
                        "Could not merge passive RLM descendants: {error:#}"
                    ));
                    Vec::new()
                }
            };
            let mut merged: Vec<_> = passive
                .iter()
                .map(crate::rlm_roster::passive_child_info)
                .filter(|info| !scope_current || info.cwd == cwd)
                .collect();
            if factory_lane {
                match stored_factory_specs(merged.clone()).await {
                    Ok(specs) => factory_specs.extend(specs),
                    Err(error) => {
                        return vec![response_line(&response_failure(
                            Some(command_id),
                            "list_saved_sessions",
                            &format!("{error:#}"),
                            None,
                        ))]
                    }
                }
            }
            for info in &merged {
                let row = saved_session_row(
                    info,
                    &persistent_shells,
                    &factory_specs,
                    &self.usage_ledger,
                    &models,
                );
                let mut item = json!({
                    "id": command_id,
                    "type": "session_list_item",
                    "command": "list_saved_sessions",
                    "session": row,
                });
                if let Some(active_session_id) = active_session_id {
                    item["activeSessionId"] = json!(active_session_id);
                }
                let _ = stream.send((vec![Outbound::Line(item)], false)).await;
            }
            infos.append(&mut merged);
        } else {
            // Sequence the catalog miss-save strictly before background family
            // reconciliation inside one task so `update_usage` always sees the
            // freshly written entries and a miss-save can never overwrite newer
            // reconciled totals.
            self.persist_catalog_and_reconcile(
                dir.clone(),
                updated_entries,
                names_seen,
                walk_covers_full_snapshot,
                infos.iter().map(|info| info.path.clone()).collect(),
            );
        }
        if file_total > 0 {
            let mut completion = json!({
                "id": command_id,
                "type": "session_list_progress",
                "command": "list_saved_sessions",
                "loaded": file_total,
                "total": file_total,
            });
            if let Some(active_session_id) = active_session_id {
                completion["activeSessionId"] = json!(active_session_id);
            }
            let _ = stream.send((vec![Outbound::Line(completion)], false)).await;
        }
        let mut lines = Vec::new();
        let sessions: Vec<Value> = infos
            .iter()
            .map(|info| {
                // Root rows stamp `usage`/`totalUsage` from the catalog
                // entry the scan just folded or served - exactly what the
                // stream sent. Falling back to the usage ledger here
                // would overwrite the cached total with the daemon's
                // pre-reconcile (empty) totals on cold start.
                let mut row = if info.parent_session_path.is_none() {
                    let spend = catalog_shared
                        .entry(&info.path)
                        .map(|entry| crate::session_scan::CachedSpend {
                            own: entry.own.clone(),
                            total: entry.total.clone(),
                        })
                        .unwrap_or_default();
                    let effective = effective_root_spend(
                        &self.usage_ledger,
                        &self.reconciled_families,
                        &info.path,
                        &spend,
                    );
                    let mut row = saved_session_row_with_spend(
                        info,
                        &persistent_shells,
                        &factory_specs,
                        &models,
                        &effective,
                    );
                    if let Some(object) = row.as_object_mut() {
                        let count = descendant_counts.count_for(&info.path);
                        object.insert("descendantCount".to_string(), json!(count));
                    }
                    row
                } else {
                    // Passive-child rows are only present when `include_passive`
                    // ran synchronous reconciliation above, so the ledger is
                    // authoritative for every descendant.
                    saved_session_row(
                        info,
                        &persistent_shells,
                        &factory_specs,
                        &self.usage_ledger,
                        &models,
                    )
                };
                let _ = &mut row;
                row
            })
            .collect();
        let mut data = json!({ "sessions": sessions, "remaining": remaining });
        if let Some(next_cursor) = next_cursor {
            data["nextCursor"] = json!(next_cursor);
        }
        lines.push(response_line(&response_success(
            Some(command_id),
            "list_saved_sessions",
            Some(data),
        )));
        let rows_with_usage = infos.iter().filter(|info| info.usage.is_some()).count();
        self.note_saved_sessions_listed(rows_with_usage);
        lines
    }

    /// The targeted family fetch: list a single root's passive (non-resident)
    /// RLM descendants on demand (lazy expand / scoped search in the TUI).
    /// No root scan runs here; only this root's family descends.
    // Nine parameters is the handler's actual request shape (command id,
    // active id, dir, root, scope, cwd, ledger, stream); a one-off struct
    // would add a layer without hiding anything.
    #[allow(clippy::too_many_arguments)]
    async fn handle_targeted_family_fetch(
        self: &Arc<Self>,
        command_id: &str,
        active_session_id: Option<&str>,
        agent_sessions_dir: &Path,
        root_session_file: &str,
        scope_current: bool,
        cwd: &str,
        ledger: &Arc<crate::rlm_ledger::RlmSpawnLedger>,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
    ) -> Vec<Value> {
        let root_path = crate::lease::canonical_session_path(Path::new(root_session_file));
        let root_display = root_path.clone();
        let resident_active_id = {
            let mut found = None;
            for resident in self.registry.list().await {
                let descriptor = resident.descriptor.lock().await;
                if let Some(session_file) = &descriptor.session_file {
                    if crate::lease::canonical_session_path(Path::new(session_file)) == root_path {
                        found = Some(descriptor.root_active_session_id.clone());
                        break;
                    }
                }
            }
            found
        };
        let walk_root = crate::rlm_roster::RosterWalkRoot {
            session_file: root_path,
            active_session_id: resident_active_id,
        };
        let ledger_for_walk = Arc::clone(ledger);
        let walk = tokio::task::spawn_blocking(move || {
            crate::rlm_roster::walk_passive_rlm_children(&ledger_for_walk, &[walk_root])
        })
        .await
        .unwrap_or_else(|error| Err(error.into()));
        let passive = match walk {
            Ok(children) => children,
            Err(error) => {
                return vec![response_line(&response_failure(
                    Some(command_id),
                    "list_saved_sessions",
                    &format!("the targeted family walk failed: {error:#}"),
                    None,
                ))];
            }
        };
        let agent_dir = self.options.agent_dir.clone();
        let scan = tokio::task::spawn_blocking(move || {
            (
                crate::persistent_shells::live_shell_rows_by_session(&agent_dir),
                crate::state_getters::worker_model_registry(&agent_dir),
            )
        })
        .await;
        let (persistent_shells, models) = match scan {
            Ok(both) => both,
            Err(error) => {
                return vec![response_line(&response_failure(
                    Some(command_id),
                    "list_saved_sessions",
                    &format!("the targeted family lookup failed: {error}"),
                    None,
                ))];
            }
        };
        let factory_lane = crate::factory_activity::factory_lane_enabled(&self.options.agent_dir);
        let infos: Vec<_> = passive
            .iter()
            .map(crate::rlm_roster::passive_child_info)
            .filter(|info| !scope_current || info.cwd == cwd)
            .collect();
        let factory_specs = if factory_lane {
            stored_factory_specs(infos.clone())
                .await
                .unwrap_or_default()
        } else {
            std::collections::HashMap::new()
        };
        // Reconcile this targeted subtree synchronously before stamping its
        // passive children so grandchildren and nested expands report exact
        // rolled-up ledger totals on the first expand.
        self.reconcile_families_now(agent_sessions_dir, vec![root_display], true)
            .await;
        for info in &infos {
            let row = saved_session_row(
                info,
                &persistent_shells,
                &factory_specs,
                &self.usage_ledger,
                &models,
            );
            let mut item = json!({
                "id": command_id,
                "type": "session_list_item",
                "command": "list_saved_sessions",
                "session": row,
            });
            if let Some(active_session_id) = active_session_id {
                item["activeSessionId"] = json!(active_session_id);
            }
            let _ = stream.send((vec![Outbound::Line(item)], false)).await;
        }
        let sessions: Vec<Value> = infos
            .iter()
            .map(|info| {
                saved_session_row(
                    info,
                    &persistent_shells,
                    &factory_specs,
                    &self.usage_ledger,
                    &models,
                )
            })
            .collect();
        vec![response_line(&response_success(
            Some(command_id),
            "list_saved_sessions",
            Some(json!({ "sessions": sessions, "remaining": 0usize })),
        ))]
    }

    /// Persist newly folded catalog miss entries and then run background
    /// family reconciliation in sequence so miss saves never clobber
    /// reconciled totals and `update_usage` always sees newly folded roots.
    fn persist_catalog_and_reconcile(
        self: &Arc<Self>,
        sessions_dir: PathBuf,
        updated_entries: Vec<(String, crate::catalog_index::CatalogEntry)>,
        names_seen: std::collections::HashSet<String>,
        walk_covers_full_snapshot: bool,
        roots: Vec<PathBuf>,
    ) {
        if updated_entries.is_empty() && !walk_covers_full_snapshot && roots.is_empty() {
            return;
        }
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            let canonical_roots: Vec<PathBuf> = roots
                .into_iter()
                .map(|root| crate::lease::canonical_session_path(&root))
                .collect();
            let changed_roots: Vec<PathBuf> = updated_entries
                .iter()
                .map(|(name, _)| crate::lease::canonical_session_path(&sessions_dir.join(name)))
                .collect();
            supervisor
                .persist_catalog_deltas(
                    &sessions_dir,
                    updated_entries,
                    &names_seen,
                    walk_covers_full_snapshot,
                    &canonical_roots,
                )
                .await;
            if !changed_roots.is_empty() {
                supervisor.invalidate_reconciled_roots(&changed_roots);
            }
            supervisor
                .reconcile_families_now(&sessions_dir, canonical_roots, false)
                .await;
        });
    }

    /// Mark canonical roots stale: completed (`Clean`) entries are removed so
    /// the next pass reconciles them, and currently `InFlight` entries set
    /// `rerun = true` so their completion does not mark them `Clean` and
    /// triggers a fresh pass.
    fn invalidate_reconciled_roots(&self, canonical_roots: &[PathBuf]) {
        let mut state = self
            .reconciled_families
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for root in canonical_roots {
            match state.get_mut(root) {
                Some(super::FamilyReconcileState::Clean) => {
                    state.remove(root);
                }
                Some(super::FamilyReconcileState::InFlight { rerun, .. }) => {
                    *rerun = true;
                }
                None => {}
            }
        }
    }

    async fn persist_catalog_deltas(
        self: &Arc<Self>,
        sessions_dir: &Path,
        updated_entries: Vec<(String, crate::catalog_index::CatalogEntry)>,
        names_seen: &std::collections::HashSet<String>,
        walk_covers_full_snapshot: bool,
        roots: &[PathBuf],
    ) {
        // Refresh cached totals in `catalog-index.json` for roots that
        // already completed reconciliation earlier in this daemon process
        // so live spend growth persists across the next cold restart.
        let already_reconciled: Vec<PathBuf> = {
            let done = self
                .reconciled_families
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            roots
                .iter()
                .map(|root| crate::lease::canonical_session_path(root))
                .filter(|root| matches!(done.get(root), Some(super::FamilyReconcileState::Clean)))
                .collect()
        };
        if updated_entries.is_empty() && !walk_covers_full_snapshot && already_reconciled.is_empty()
        {
            return;
        }
        let save_dir = sessions_dir.to_path_buf();
        let names_seen = names_seen.clone();
        let io_lock = Arc::clone(&self.catalog_index_io);
        let usage = Arc::clone(&self.usage_ledger);
        let _ = tokio::task::spawn_blocking(move || {
            let _guard = io_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut merged = crate::catalog_index::CatalogIndex::load(&save_dir);
            let mut dirty = !updated_entries.is_empty();
            for (name, mut entry) in updated_entries {
                if let Some(existing) = merged.entries.get(&name) {
                    if existing.len == entry.len
                        && existing.mtime_secs == entry.mtime_secs
                        && existing.mtime_nanos == entry.mtime_nanos
                        && existing.total.is_some()
                    {
                        entry.total.clone_from(&existing.total);
                    }
                }
                merged.entries.insert(name, entry);
            }
            for root in already_reconciled {
                let (own, total) = usage.spend_summaries(&root);
                if let Some(existing) = merged.entry(&root) {
                    if existing.own != own || existing.total != total {
                        merged.update_usage(&root, own, total);
                        dirty = true;
                    }
                }
            }
            if walk_covers_full_snapshot {
                let before = merged.entries.len();
                merged.retain_present(&names_seen);
                dirty |= merged.entries.len() != before;
            }
            if dirty {
                if let Err(error) = merged.save(&save_dir) {
                    eprintln!("pa-daemon: catalog index save failed: {error}");
                }
            }
        })
        .await;
    }

    async fn reconcile_families_now(
        self: &Arc<Self>,
        sessions_dir: &Path,
        roots: Vec<PathBuf>,
        force: bool,
    ) {
        let mut pending: Vec<PathBuf> = roots
            .into_iter()
            .map(|root| crate::lease::canonical_session_path(&root))
            .collect();
        if force {
            self.invalidate_reconciled_roots(&pending);
        }
        // Track roots this call already failed to reconcile so a persistent
        // error cannot spin forever.
        let mut failed_here: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

        while !pending.is_empty() {
            let mut fresh: Vec<(PathBuf, Arc<tokio::sync::Notify>)> = Vec::new();
            let mut in_flight: Vec<(PathBuf, Arc<tokio::sync::Notify>)> = Vec::new();
            {
                let mut state = self
                    .reconciled_families
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for root in std::mem::take(&mut pending) {
                    if failed_here.contains(&root) {
                        continue;
                    }
                    match state.get(&root) {
                        Some(super::FamilyReconcileState::Clean) => {}
                        Some(super::FamilyReconcileState::InFlight { notify, .. }) => {
                            in_flight.push((root, Arc::clone(notify)));
                        }
                        None => {
                            let notify = Arc::new(tokio::sync::Notify::new());
                            state.insert(
                                root.clone(),
                                super::FamilyReconcileState::InFlight {
                                    notify: Arc::clone(&notify),
                                    rerun: false,
                                },
                            );
                            fresh.push((root, notify));
                        }
                    }
                }
            }

            if !fresh.is_empty() {
                let usage = Arc::clone(&self.usage_ledger);
                let fresh_roots: Vec<PathBuf> =
                    fresh.iter().map(|(root, _)| root.clone()).collect();
                let reconcile = tokio::task::spawn_blocking(move || {
                    let mut moved_all = Vec::new();
                    let mut succeeded: Vec<PathBuf> = Vec::new();
                    let mut failed: Vec<PathBuf> = Vec::new();
                    for root in fresh_roots {
                        match usage.reconcile_family(&root) {
                            Ok(moved) => {
                                if !moved.is_empty() {
                                    moved_all.extend(moved);
                                }
                                succeeded.push(root);
                            }
                            Err(error) => {
                                eprintln!("pa-daemon: usage ledger reconcile failed: {error:#}");
                                failed.push(root);
                            }
                        }
                    }
                    (moved_all, succeeded, failed)
                });
                let Ok((moved, succeeded, failed)) = reconcile.await else {
                    let mut state = self
                        .reconciled_families
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (root, notify) in &fresh {
                        state.remove(root);
                        failed_here.insert(root.clone());
                        notify.notify_waiters();
                    }
                    break;
                };
                {
                    let mut state = self
                        .reconciled_families
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for root in &failed {
                        state.remove(root);
                        failed_here.insert(root.clone());
                    }
                    for root in &succeeded {
                        let needs_rerun = matches!(
                            state.get(root),
                            Some(super::FamilyReconcileState::InFlight { rerun: true, .. })
                        );
                        if needs_rerun {
                            state.remove(root);
                            pending.push(root.clone());
                        } else {
                            state.insert(root.clone(), super::FamilyReconcileState::Clean);
                        }
                    }
                    for (_, notify) in &fresh {
                        notify.notify_waiters();
                    }
                }
                self.push_spend(&moved);
                if !succeeded.is_empty() {
                    let save_dir = sessions_dir.to_path_buf();
                    let io_lock = Arc::clone(&self.catalog_index_io);
                    let usage = Arc::clone(&self.usage_ledger);
                    let _ = tokio::task::spawn_blocking(move || {
                        let _guard = io_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut catalog = crate::catalog_index::CatalogIndex::load(&save_dir);
                        for path in succeeded {
                            let (own, total) = usage.spend_summaries(&path);
                            catalog.update_usage(&path, own, total);
                        }
                        if let Err(error) = catalog.save(&save_dir) {
                            eprintln!("pa-daemon: catalog index update save failed: {error}");
                        }
                    })
                    .await;
                }
            }

            for (root, notify) in in_flight {
                // Re-check under the lock after registering `notified()` so a
                // completion that landed between the initial lookup and now
                // never blocks forever.
                let fut = notify.notified();
                tokio::pin!(fut);
                fut.as_mut().enable();
                let still_in_flight = {
                    let state = self
                        .reconciled_families
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    matches!(
                        state.get(&root),
                        Some(super::FamilyReconcileState::InFlight { notify: current, .. })
                            if Arc::ptr_eq(current, &notify)
                    )
                };
                if still_in_flight {
                    fut.await;
                }
                // Verify the root actually reached the completed state; if the
                // prior task failed, was invalidated mid-flight (`rerun`), or
                // another caller started a retry, re-queue so we wait for a
                // clean completion or run the fresh pass ourselves.
                let completed = {
                    let state = self
                        .reconciled_families
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    matches!(state.get(&root), Some(super::FamilyReconcileState::Clean))
                };
                if !completed {
                    pending.push(root);
                }
            }
        }
    }

    pub(super) async fn handle_list(
        self: &Arc<Self>,
        command_id: String,
        type_name: String,
        all: Option<bool>,
        cwd: Option<String>,
        session_dir: Option<String>,
    ) -> DaemonResponse {
        let dir = match session_dir.as_deref() {
            Some(dir) => paths::expand_tilde(dir),
            None => paths::sessions_dir(&self.options.agent_dir),
        };
        let dir = match dir {
            Ok(dir) => dir,
            Err(error) => {
                return response_failure(Some(&command_id), &type_name, &error.to_string(), None);
            }
        };
        let summaries: Vec<Value> = if let Some(true) = all {
            // TS `buildSessionList` order: saved rows (resident ones replaced in place by
            // their live summary), then passive children, then resident-only rows.
            let mut residents = Vec::new();
            let mut resident_files = Vec::new();
            for resident in self.registry.list().await {
                let descriptor = resident.descriptor.lock().await;
                if let Some(session_file) = &descriptor.session_file {
                    residents.push(Arc::clone(&resident));
                    // Resident roots carry their active session id so passive children of a
                    // resident parent report parentActiveSessionId.
                    resident_files.push(super::known_sessions::ResidentFile {
                        session_file: PathBuf::from(session_file),
                        active_session_id: descriptor.root_active_session_id.clone(),
                    });
                }
            }
            let mut resident_summaries = self.worker_summaries(&residents).await;
            let roots = match self.known_session_roots(dir, resident_files, false).await {
                Ok(roots) => roots,
                Err(error) => {
                    return response_failure(
                        Some(&command_id),
                        &type_name,
                        &error.to_string(),
                        None,
                    );
                }
            };
            let scan = tokio::task::spawn_blocking(move || {
                super::known_sessions::scan_known_sessions(&roots, cwd.as_deref())
            });
            let known = match scan.await {
                Ok(known) => known,
                Err(error) => {
                    return response_failure(
                        Some(&command_id),
                        &type_name,
                        &format!("the saved-session scan failed: {error}"),
                        None,
                    );
                }
            };
            for warning in &known.warnings {
                self.log_line(warning);
            }
            if let Some(message) = known.walk_errors.first() {
                self.log_line(message);
                return response_failure(Some(&command_id), &type_name, message, None);
            }
            let usage = Arc::clone(&self.usage_ledger);
            let stamp = tokio::task::spawn_blocking(move || {
                let mut moved = Vec::new();
                // A resident row keeps its live summary (its index); a family
                // that ran without this supervisor reconciles before its row
                // is stamped.
                let saved: Vec<Result<Value, usize>> = known
                    .saved
                    .iter()
                    .map(|(info, resident)| {
                        if let Some(index) = resident {
                            return Err(*index);
                        }
                        match usage.reconcile_family(&info.path) {
                            Ok(sessions) => moved.extend(sessions),
                            Err(error) => {
                                eprintln!("pa-daemon: usage ledger reconcile failed: {error:#}");
                            }
                        }
                        Ok(saved_session_summary(info, &usage))
                    })
                    .collect();
                let children: Vec<Value> = known
                    .children
                    .iter()
                    .map(|child| {
                        let mut summary = crate::rlm_roster::passive_child_summary(child);
                        if let Some(object) = summary.as_object_mut() {
                            usage.stamp(object, &child.info.path);
                        }
                        summary
                    })
                    .collect();
                (known.resident_only, saved, children, moved)
            });
            let (resident_only, saved, children, moved) = match stamp.await {
                Ok(stamped) => stamped,
                Err(error) => {
                    return response_failure(
                        Some(&command_id),
                        &type_name,
                        &format!("the saved-session scan failed: {error}"),
                        None,
                    );
                }
            };
            // The reconciled families' roster rows follow the ledger.
            self.push_spend(&moved);
            let mut summaries: Vec<Value> = saved
                .into_iter()
                .map(|row| {
                    row.unwrap_or_else(|index| std::mem::take(&mut resident_summaries[index]))
                })
                .collect();
            summaries.extend(children);
            summaries.extend(
                resident_only
                    .into_iter()
                    .map(|index| std::mem::take(&mut resident_summaries[index])),
            );
            summaries
        } else {
            // Live residents of this supervisor.
            let residents = self.registry.list().await;
            self.worker_summaries(&residents).await
        };
        response_success(
            Some(&command_id),
            &type_name,
            Some(json!({ "sessions": summaries })),
        )
    }

    /// One resident's live summary (`get_state`), with the recovering-row
    /// fallback for an unreachable worker.
    async fn worker_summary(self: &Arc<Self>, resident: &Arc<ResidentWorker>) -> Value {
        let response = self
            .route_command_typed(
                resident,
                "get_state",
                json!({}),
                SUMMARY_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await;
        if let Some(mut summary) = response
            .ok()
            .filter(|response| response.success)
            .and_then(|response| response.data)
        {
            let file = summary
                .get("sessionFile")
                .and_then(Value::as_str)
                .filter(|file| !file.is_empty())
                .map(PathBuf::from);
            if let Some(file) = file {
                // A worker that sends no usage reports (an older binary kept
                // across an update, a scripted harness engine) reconciles on
                // a usage-row counter mismatch.
                let ledger = Arc::clone(&self.usage_ledger);
                let reconcile_file = file.clone();
                match tokio::task::spawn_blocking(move || ledger.reconcile(&reconcile_file)).await {
                    Ok(Ok(moved)) => self.push_spend(&moved),
                    Ok(Err(error)) => {
                        self.log_line(&format!("usage ledger reconcile failed: {error:#}"));
                    }
                    Err(error) => self.log_line(&format!("usage ledger reconcile failed: {error}")),
                }
                if let Some(object) = summary.as_object_mut() {
                    self.usage_ledger.stamp(object, &file);
                }
            }
            return summary;
        }
        let root_active_session_id = resident
            .descriptor
            .lock()
            .await
            .root_active_session_id
            .clone();
        let roster = self
            .roster
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut summary = offline_summary(&resident.worker_id);
        // A failed live pull loses activity, not the supervisor's trusted family
        // binding. Never borrow identity from a row now owned by another worker.
        if let Some(entry) = roster
            .by_active_session_id(&root_active_session_id)
            .filter(|entry| entry.worker_id.as_deref() == Some(resident.worker_id.as_str()))
        {
            for key in [
                "parentActiveSessionId",
                "parentSessionId",
                "parentSessionPath",
                "sessionName",
            ] {
                if let Some(value) = entry.summary.get(key) {
                    summary[key] = value.clone();
                }
            }
        }
        summary
    }

    async fn worker_summaries(self: &Arc<Self>, residents: &[Arc<ResidentWorker>]) -> Vec<Value> {
        join_all(
            residents
                .iter()
                .map(|resident| self.worker_summary(resident)),
        )
        .await
    }

    pub(crate) async fn handle_create(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: String,
    ) -> Result<Value> {
        // The per-file open single-flight: a concurrent open waits behind this one and then
        // reuses the worker it launched (both launches would race the session lease).
        let opening_guard = self.opening_guard(command).await?;
        // The reuse seam: an open of a file a live worker already serves answers the LIVE
        // binding instead of launching a second worker; it runs BEFORE the name check.
        if let Some(summary) = self
            .reuse_live_worker_for_create(command, &client_id)
            .await?
        {
            return Ok(summary);
        }
        // TS `createRlmSubagentRuntime` (#2396): the sibling name is held under a daemon-wide
        // reservation for the whole admission, so a same-name sibling landing mid-admission
        // fails closed. Only a `kind: "subagent"` create reserves; the binding owns the guard.
        let resolved_scope = match command {
            DaemonCommand::Create {
                name: Some(name), ..
            } => Some(self.resolved_create_name_scope(command, name).await),
            _ => None,
        };
        let _name_reservation =
            self.reserve_subagent_create_name(command, resolved_scope.as_ref())?;
        if let Some(scope) = resolved_scope.as_ref() {
            self.assert_session_name_available(scope).await?;
        }
        // Only a `client_owned`-lifecycle create is client-owned; unspecified and `Resident`
        // are unowned. RLM child spawns declare `Resident`, so a spawned child never
        // inherits the client's ownership (an owned child's rows would die with a stop).
        let create_lifecycle = match command {
            DaemonCommand::Create { lifecycle, .. } => *lifecycle,
            _ => None,
        };
        let owner_client_id = match create_lifecycle {
            Some(DaemonSessionLifecycle::ClientOwned) => Some(client_id),
            _ => None,
        };
        let (resident, create_summary) = self
            .launch_worker(command, owner_client_id, RosterFamilySeedOwner::Create)
            .await?;
        // The single-flight stays held through the spawn admission below: an admission
        // failure tears the resident down, and a concurrent open that had just reused it
        // would hold a summary for a gone worker. The ledger is the only topology store.
        if let Err(error) = self
            .record_rlm_child_admission(command, &create_summary)
            .await
        {
            // Never leave an admitted-but-unrecorded child running: the
            // ledger is the only topology store.
            let _ = self.stop_worker(&resident).await;
            return Err(error);
        }
        // Keep concurrent opens behind the first family's edge-only seed.
        // Prefer a fresh get_state, but a degraded one falls back to the authoritative
        // create summary instead of failing the spawn.
        let summary = match self
            .route_command_typed(
                &resident,
                "get_state",
                json!({}),
                ROUTE_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await
        {
            Ok(response) if response.success => {
                response.data.unwrap_or_else(|| create_summary.clone())
            }
            _ => create_summary.clone(),
        };
        // The new session joins the agent roster immediately, as an authoritative pull
        // write (its counter raises the resident's stale-delta watermark).
        self.write_roster_summary_for_resident(&resident, &summary)
            .await;
        if let Some(root) = summary
            .get("sessionFile")
            .and_then(Value::as_str)
            .or_else(|| create_summary.get("sessionFile").and_then(Value::as_str))
        {
            let seeded = self.seed_roster_family_edges(Path::new(root)).await;
            if !seeded.is_empty() {
                drop(self.spawn_seeded_hydration(seeded));
            }
        }
        drop(opening_guard);
        Ok(summary)
    }

    async fn assert_session_name_available(self: &Arc<Self>, scope: &NameScope) -> Result<()> {
        if scope.name.trim().is_empty() {
            return Err(anyhow!("Session name cannot be empty"));
        }
        let target_key = reservation_key(scope);
        let residents = self.registry.list().await;
        let mut live_worker_ids = std::collections::HashSet::with_capacity(residents.len());
        let mut resident_scopes: Vec<(String, Option<NameScope>)> =
            Vec::with_capacity(residents.len());
        for resident in &residents {
            live_worker_ids.insert(resident.worker_id.clone());
            let descriptor = resident.descriptor.lock().await;
            let fallback_scope = descriptor_name_scope(&descriptor);
            resident_scopes.push((resident.worker_id.clone(), fallback_scope));
        }
        let mut roster_covered_workers = std::collections::HashSet::new();
        {
            let roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for entry in roster.entries() {
                let Some(worker_id) = entry.worker_id.as_deref() else {
                    continue;
                };
                if !live_worker_ids.contains(worker_id) {
                    continue;
                }
                if entry.summary.get("sessionName").is_some() {
                    roster_covered_workers.insert(worker_id.to_string());
                }
                if let Some(existing_scope) = summary_name_scope(&entry.summary) {
                    if reservation_key(&existing_scope) == target_key {
                        return Err(anyhow!(name_unavailable_error(&scope.name, scope.depth)));
                    }
                }
            }
        }
        for (worker_id, fallback_scope) in resident_scopes {
            if roster_covered_workers.contains(&worker_id) {
                continue;
            }
            if let Some(existing_scope) = fallback_scope {
                if reservation_key(&existing_scope) == target_key {
                    return Err(anyhow!(name_unavailable_error(&scope.name, scope.depth)));
                }
            }
        }
        Ok(())
    }
    fn reserve_subagent_create_name(
        self: &Arc<Self>,
        command: &DaemonCommand,
        resolved_scope: Option<&NameScope>,
    ) -> Result<Option<CreateNameReservation>> {
        let DaemonCommand::Create {
            name,
            runtime_metadata,
            ..
        } = command
        else {
            return Ok(None);
        };
        let (Some(name), Some(metadata)) = (name, runtime_metadata) else {
            return Ok(None);
        };
        if metadata.get("kind").and_then(Value::as_str) != Some("subagent") {
            return Ok(None);
        }
        let owned_scope;
        let scope = if let Some(scope) = resolved_scope {
            scope
        } else {
            owned_scope = create_name_scope(command, name);
            &owned_scope
        };
        let key = reservation_key(scope);
        let reserved = self
            .pending_session_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
        if !reserved {
            bail!(name_unavailable_error(name, scope.depth));
        }
        Ok(Some(CreateNameReservation {
            supervisor: Arc::clone(self),
            key,
        }))
    }
}

impl Supervisor {
    async fn resolved_create_name_scope(&self, command: &DaemonCommand, name: &str) -> NameScope {
        let mut scope = create_name_scope(command, name);
        let DaemonCommand::Create {
            session_path: Some(session_path),
            config,
            ..
        } = command
        else {
            return scope;
        };
        let config_obj = config.as_ref().and_then(Value::as_object);
        let has_explicit_depth = config_obj
            .and_then(|cfg| cfg.get("rlmDepth"))
            .and_then(Value::as_u64)
            .is_some();
        if has_explicit_depth && scope.parent_session_path.is_some() {
            return scope;
        }
        let Ok(mut expanded) = paths::expand_tilde(session_path) else {
            return scope;
        };
        if expanded.is_relative() {
            if let Some(cwd) = config_obj
                .and_then(|cfg| cfg.get("cwd"))
                .and_then(Value::as_str)
                .filter(|cwd| !cwd.is_empty())
            {
                if let Ok(base) = paths::expand_tilde(cwd) {
                    expanded = base.join(expanded);
                }
            }
        }
        let canonical = crate::lease::canonical_session_path(&expanded)
            .to_string_lossy()
            .to_string();
        let roster_match = {
            let roster = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            roster.by_session_file(&canonical).map(|entry| {
                (
                    entry
                        .summary
                        .get("rlmDepth")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    entry
                        .summary
                        .get("parentSessionId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string),
                    entry
                        .summary
                        .get("parentSessionPath")
                        .and_then(Value::as_str)
                        .filter(|path| !path.is_empty())
                        .map(str::to_string),
                )
            })
        };
        let (saved_depth, saved_parent_id, saved_parent_path) = if let Some(found) = roster_match {
            found
        } else {
            let path_for_read = expanded.clone();
            let Some(info) = tokio::task::spawn_blocking(move || {
                crate::session_store::read_session_info(&path_for_read)
            })
            .await
            .ok()
            .flatten() else {
                return scope;
            };
            (info.rlm_depth, None, info.parent_session_path)
        };
        if !has_explicit_depth {
            scope.depth = saved_depth;
        }
        if scope.parent_session_path.is_none() {
            scope.parent_session_path = saved_parent_path;
        }
        if scope.parent_session_id.is_none() {
            scope.parent_session_id = saved_parent_id;
        }
        scope
    }
}

fn create_name_scope(command: &DaemonCommand, name: &str) -> NameScope {
    let DaemonCommand::Create {
        config,
        runtime_metadata,
        ..
    } = command
    else {
        return NameScope {
            id: String::new(),
            name: name.to_string(),
            depth: 0,
            parent_session_id: None,
            parent_session_path: None,
        };
    };
    let config_obj = config.as_ref().and_then(Value::as_object);
    let meta_obj = runtime_metadata.as_ref().and_then(Value::as_object);
    let depth = config_obj
        .and_then(|cfg| cfg.get("rlmDepth"))
        .or_else(|| meta_obj.and_then(|meta| meta.get("rlmDepth")))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let parent_session_id = meta_obj
        .and_then(|meta| meta.get("parentSessionId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let parent_session_path = config_obj
        .and_then(|cfg| cfg.get("parentSessionPath"))
        .or_else(|| meta_obj.and_then(|meta| meta.get("parentSessionFile")))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_string);
    NameScope {
        id: String::new(),
        name: name.to_string(),
        depth,
        parent_session_id,
        parent_session_path,
    }
}

fn summary_name_scope(summary: &Value) -> Option<NameScope> {
    let name = summary
        .get("sessionName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?
        .to_string();
    let depth = summary.get("rlmDepth").and_then(Value::as_u64).unwrap_or(0) as u32;
    let parent_session_id = summary
        .get("parentSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let parent_session_path = summary
        .get("parentSessionPath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_string);
    Some(NameScope {
        id: summary
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        name,
        depth,
        parent_session_id,
        parent_session_path,
    })
}

fn descriptor_name_scope(
    descriptor: &pa_types::daemon::DaemonWorkerDescriptor,
) -> Option<NameScope> {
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
    Some(NameScope {
        id: descriptor.root_session_id.clone().unwrap_or_default(),
        name,
        depth,
        parent_session_id,
        parent_session_path,
    })
}

pub(super) fn saved_session_summary(
    info: &crate::session_store::SessionInfo,
    usage: &crate::usage_ledger::UsageLedger,
) -> Value {
    let mut row = json!({
        "id": info.id,
        // TS `inactiveLifecycleForSession`: archived/crash markers stay archived;
        // everything else is live once a message exists, draft otherwise.
        "lifecycle": match info.state.as_deref() {
            Some("archived" | "crash") => "archived",
            _ if info.message_count > 0 => "live",
            _ => "draft",
        },
        "activity": "idle",
        "isSessionActive": false,
        "activeSessionId": info.id,
        "sessionId": info.id,
        "sessionFile": info.path.to_string_lossy(),
        "sessionName": info.name,
        "cwd": info.cwd,
        "isStreaming": false,
        "isCompacting": false,
        "attachedClients": 0,
        "messageCount": info.message_count,
        "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
        "created": info.created,
        "modified": info.modified,
        "firstMessage": info.first_message,
        "rlmDepth": info.rlm_depth,
    });
    // TS `summaryForInactiveSession` publishes the header binding: the
    // parent path only when one is recorded (TS's `undefined` is omitted).
    if let Some(parent) = &info.parent_session_path {
        if let Some(object) = row.as_object_mut() {
            object.insert("parentSessionPath".to_string(), json!(parent));
        }
    }
    // The persisted thinking level rides every saved-session summary row: the agents-view
    // Model column renders "model:level" for sessions without a live worker.
    if let Some(level) = &info.thinking_level {
        if let Some(object) = row.as_object_mut() {
            object.insert("thinkingLevel".to_string(), json!(level));
        }
    }
    // The usage ledger's own and total spend (total = own + every descendant's).
    if let Some(object) = row.as_object_mut() {
        usage.stamp(object, &info.path);
    }
    row
}

fn offline_summary(worker_id: &str) -> Value {
    json!({
        "id": worker_id,
        "lifecycle": "recovering",
        "activity": "idle",
        "isSessionActive": false,
        "sessionId": "",
        "cwd": "",
        "isStreaming": false,
        "isCompacting": false,
        "attachedClients": 0,
        "messageCount": 0,
        "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
    })
}

/// Read one session's stored factory specs (its local harness store's factory entries) into a
/// listing's map: a listing reads each store once, and only sessions holding specs get an entry.
fn count_factory_specs(
    info: &crate::session_store::SessionInfo,
    factory_specs: &mut std::collections::HashMap<String, usize>,
) {
    let specs = crate::scheduled_jobs::session_artifact_dir(&info.path, &info.id)
        .map_or(0, |dir| {
            crate::factory_activity::stored_factory_spec_count(&dir)
        });
    if specs > 0 {
        factory_specs.insert(info.id.clone(), specs);
    }
}

/// The sessions' stored factory specs, read off the async executor.
pub(super) async fn stored_factory_specs(
    infos: Vec<crate::session_store::SessionInfo>,
) -> Result<std::collections::HashMap<String, usize>> {
    tokio::task::spawn_blocking(move || {
        let mut factory_specs = std::collections::HashMap::new();
        for info in &infos {
            count_factory_specs(info, &mut factory_specs);
        }
        factory_specs
    })
    .await
    .map_err(|error| anyhow!("saved-session factory spec reader failed: {error}"))
}

pub(super) fn saved_session_row(
    info: &crate::session_store::SessionInfo,
    persistent_shells: &std::collections::HashMap<String, Vec<Value>>,
    factory_specs: &std::collections::HashMap<String, usize>,
    usage: &crate::usage_ledger::UsageLedger,
    models: &pa_core::models::ModelRegistry,
) -> Value {
    let mut row = json!({
        "path": info.path.to_string_lossy(),
        "id": info.id,
        "cwd": info.cwd,
        "rlmDepth": info.rlm_depth,
        "created": info.created,
        "modified": info.modified,
        "messageCount": info.message_count,
        "firstMessage": info.first_message,
        "state": info.state.as_ref().map(|state| json!({ "status": state })),
    });
    let object = row.as_object_mut().expect("row object");
    if let Some(name) = &info.name {
        object.insert("name".to_string(), json!(name));
    }
    if let Some(parent) = &info.parent_session_path {
        object.insert("parentSessionPath".to_string(), json!(parent));
    }
    if let Some((provider, model_id)) = &info.model {
        object.insert(
            "model".to_string(),
            json!({ "provider": provider, "modelId": model_id }),
        );
        if let Some(window) =
            crate::context_tree_children::context_window_of(models, provider, model_id)
        {
            object.insert("contextWindow".to_string(), json!(window));
        }
    }
    if let Some(tokens) = info.context_tokens {
        object.insert("contextTokens".to_string(), json!(tokens));
    }
    usage.stamp(object, &info.path);
    // The persisted thinking level rides the catalog row too: the TUI merges it into
    // live summaries that lack one.
    if let Some(level) = &info.thinking_level {
        object.insert("thinkingLevel".to_string(), json!(level));
    }
    // Persistent `bash()` shells outlive the session's kernel: an inactive row still
    // shows the live ones (kernel activity row shape). Its stored factory specs are
    // durable harness entries, readable without a kernel too.
    if let Some(shells) = persistent_shells.get(&info.id) {
        object.insert("persistentShells".to_string(), json!(shells));
    }
    if let Some(specs) = factory_specs.get(&info.id) {
        object.insert("factorySpecs".to_string(), json!(specs));
    }
    row
}

/// Row builder for the catalog-serving path: like [`saved_session_row`]
/// but stamps `usage`/`totalUsage` from the catalog-cached spend (bypassing
/// the usage-ledger's shard reads on cold start). The `descendantCount`
/// field is added by the caller from the in-memory spawn ledger.
pub(super) fn saved_session_row_with_spend(
    info: &crate::session_store::SessionInfo,
    persistent_shells: &std::collections::HashMap<String, Vec<Value>>,
    factory_specs: &std::collections::HashMap<String, usize>,
    models: &pa_core::models::ModelRegistry,
    spend: &crate::session_scan::CachedSpend,
) -> Value {
    let mut row = json!({
        "path": info.path.to_string_lossy(),
        "id": info.id,
        "cwd": info.cwd,
        "rlmDepth": info.rlm_depth,
        "created": info.created,
        "modified": info.modified,
        "messageCount": info.message_count,
        "firstMessage": info.first_message,
        "state": info.state.as_ref().map(|state| json!({ "status": state })),
    });
    let object = row.as_object_mut().expect("row object");
    if let Some(name) = &info.name {
        object.insert("name".to_string(), json!(name));
    }
    if let Some(parent) = &info.parent_session_path {
        object.insert("parentSessionPath".to_string(), json!(parent));
    }
    if let Some((provider, model_id)) = &info.model {
        object.insert(
            "model".to_string(),
            json!({ "provider": provider, "modelId": model_id }),
        );
        if let Some(window) =
            crate::context_tree_children::context_window_of(models, provider, model_id)
        {
            object.insert("contextWindow".to_string(), json!(window));
        }
    }
    if let Some(tokens) = info.context_tokens {
        object.insert("contextTokens".to_string(), json!(tokens));
    }
    crate::usage_ledger::stamp_summary(object, spend.own.as_ref(), spend.total.as_ref());
    if let Some(level) = &info.thinking_level {
        object.insert("thinkingLevel".to_string(), json!(level));
    }
    if let Some(shells) = persistent_shells.get(&info.id) {
        object.insert("persistentShells".to_string(), json!(shells));
    }
    if let Some(specs) = factory_specs.get(&info.id) {
        object.insert("factorySpecs".to_string(), json!(specs));
    }
    row
}

/// Prefer live/reconciled spend from `usage_ledger` ONLY after this daemon
/// has completed `reconcile_family` for `root`. Before reconciliation
/// completes, return the catalog index's cached spend directly so cold
/// listings never read usage shards or undercount with partial shard totals.
fn effective_root_spend(
    usage: &crate::usage_ledger::UsageLedger,
    reconciled_families: &std::sync::Mutex<
        std::collections::HashMap<PathBuf, super::FamilyReconcileState>,
    >,
    root: &Path,
    cached: &crate::session_scan::CachedSpend,
) -> crate::session_scan::CachedSpend {
    let canonical = crate::lease::canonical_session_path(root);
    let is_reconciled = matches!(
        reconciled_families
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&canonical),
        Some(super::FamilyReconcileState::Clean)
    );
    if is_reconciled {
        let (live_own, live_total) = usage.spend_summaries(&canonical);
        if live_total.is_some() {
            return crate::session_scan::CachedSpend {
                own: live_own.or_else(|| cached.own.clone()),
                total: live_total,
            };
        }
    }
    cached.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backpressure::WORKER_INFLIGHT_CAPACITY;
    use crate::registry::{WorkerReply, WorkerRequest};
    use crate::supervisor::SupervisorOptions;
    use pa_types::daemon::DaemonWorkerDescriptor;

    fn resident(worker_id: &str, session_file: Option<&Path>) -> Arc<ResidentWorker> {
        let mut descriptor = json!({
            "version": 2,
            "workerId": worker_id,
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test",
            "rootActiveSessionId": "none",
            "createdAt": "2026-09-26T00:00:00Z",
            "updatedAt": "2026-09-26T00:00:00Z",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        });
        if let Some(session_file) = session_file {
            descriptor["sessionFile"] = json!(session_file.to_string_lossy());
        }
        let descriptor: DaemonWorkerDescriptor =
            serde_json::from_value(descriptor).expect("descriptor");
        ResidentWorker::new(
            worker_id.to_string(),
            descriptor,
            PathBuf::from("/tmp/none.descriptor.json"),
        )
    }

    async fn wedged_worker(
        resident: &Arc<ResidentWorker>,
    ) -> tokio::sync::mpsc::Receiver<WorkerRequest> {
        let (cmd_tx, cmd_rx) =
            tokio::sync::mpsc::channel::<WorkerRequest>(WORKER_INFLIGHT_CAPACITY);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        cmd_rx
    }

    async fn responsive_worker(resident: &Arc<ResidentWorker>, state: Value) {
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::channel::<WorkerRequest>(WORKER_INFLIGHT_CAPACITY);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        let responder = Arc::clone(resident);
        tokio::spawn(async move {
            while let Some(request) = cmd_rx.recv().await {
                let reply = responder.pending.lock().await.remove(&request.request_id);
                if let Some(reply) = reply {
                    let _ = reply.send(WorkerReply::Typed(response_success(
                        Some(&request.request_id),
                        &request.command_type,
                        Some(state.clone()),
                    )));
                }
            }
        });
    }

    fn supervisor(dir: &Path) -> Supervisor {
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir: dir.join("agent"),
        })
        .expect("supervisor")
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_resident_does_not_hold_the_all_true_list_past_the_client_deadline() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let wedged = resident("w-wedged", Some(&dir.path().join("w-wedged.jsonl")));
        let _wedged_rx = wedged_worker(&wedged).await;
        supervisor.registry.insert(Arc::clone(&wedged)).await;
        let healthy = resident("w-healthy", Some(&dir.path().join("w-healthy.jsonl")));
        let state =
            json!({ "id": "w-healthy", "lifecycle": "live", "sessionName": "healthy-name" });
        responsive_worker(&healthy, state).await;
        supervisor.registry.insert(Arc::clone(&healthy)).await;

        let start = tokio::time::Instant::now();
        let response = supervisor
            .handle_list("l1".to_string(), "list".to_string(), Some(true), None, None)
            .await;
        let elapsed = start.elapsed();

        assert!(response.success);
        let rows = response
            .data
            .expect("sessions data")
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .expect("session rows");
        let wedged_row = rows
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some("w-wedged"))
            .expect("wedged row");
        assert_eq!(
            wedged_row.get("lifecycle").and_then(Value::as_str),
            Some("recovering")
        );
        let healthy_row = rows
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some("w-healthy"))
            .expect("healthy row");
        assert_eq!(
            healthy_row.get("sessionName").and_then(Value::as_str),
            Some("healthy-name")
        );
        assert!(
            elapsed < std::time::Duration::from_millis(ROUTE_TIMEOUT_MS),
            "one wedged resident held the list for {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_degraded_summary_keeps_only_its_own_workers_family_binding() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let resident = resident("sibling", None);
        resident.descriptor.lock().await.root_active_session_id = "sibling".to_string();
        let _requests = wedged_worker(&resident).await;
        let binding = json!({
            "activeSessionId": "sibling", "sessionId": "session-sibling",
            "sessionName": "sibling-name", "parentActiveSessionId": "parent",
            "parentSessionId": "session-parent", "parentSessionPath": "/parent.jsonl",
        });
        supervisor
            .roster
            .lock()
            .unwrap()
            .write_summary(binding.clone(), Some("sibling"), None);
        let summary = supervisor.worker_summary(&resident).await;
        let mut expected = offline_summary("sibling");
        expected["sessionName"] = binding["sessionName"].clone();
        expected["parentActiveSessionId"] = binding["parentActiveSessionId"].clone();
        expected["parentSessionId"] = binding["parentSessionId"].clone();
        expected["parentSessionPath"] = binding["parentSessionPath"].clone();
        assert_eq!(summary, expected);

        supervisor
            .roster
            .lock()
            .unwrap()
            .write_summary(binding, Some("replacement"), None);
        assert_eq!(
            supervisor.worker_summary(&resident).await,
            offline_summary("sibling")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_named_create_name_check_does_not_wait_out_the_client_deadline_behind_a_wedged_resident(
    ) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let wedged = resident("w-wedged", None);
        let _wedged_rx = wedged_worker(&wedged).await;
        supervisor.registry.insert(Arc::clone(&wedged)).await;

        let start = tokio::time::Instant::now();
        let scope = NameScope {
            id: String::new(),
            name: "fresh-name".to_string(),
            depth: 0,
            parent_session_id: None,
            parent_session_path: None,
        };
        let verdict = supervisor.assert_session_name_available(&scope).await;
        let elapsed = start.elapsed();

        assert!(verdict.is_ok(), "an unreachable resident is skipped");
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "the in-memory name check waited {elapsed:?} behind one wedged resident"
        );
    }

    #[tokio::test]
    async fn named_create_name_check_sends_zero_get_state_rpcs_and_scopes_by_parent() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let parent_a = dir.path().join("parent-a.jsonl");
        let parent_b = dir.path().join("parent-b.jsonl");
        let mut receivers = Vec::new();
        for index in 0..64 {
            let worker_id = format!("w-{index}");
            let worker = resident(&worker_id, None);
            let rx = wedged_worker(&worker).await;
            receivers.push(rx);
            supervisor.registry.insert(Arc::clone(&worker)).await;
            supervisor.roster.lock().unwrap().write_summary(
                json!({
                    "activeSessionId": worker_id,
                    "sessionId": format!("sess-{index}"),
                    "sessionName": format!("worker-{index}"),
                    "rlmDepth": 1,
                    "parentSessionPath": parent_a.to_string_lossy(),
                }),
                Some(&worker_id),
                None,
            );
        }

        let dup_same_parent = NameScope {
            id: String::new(),
            name: "worker-7".to_string(),
            depth: 1,
            parent_session_id: None,
            parent_session_path: Some(parent_a.to_string_lossy().to_string()),
        };
        let err = supervisor
            .assert_session_name_available(&dup_same_parent)
            .await
            .expect_err("duplicate sibling name under same parent must fail");
        assert!(
            err.to_string().contains("depth 1 under this parent"),
            "unexpected error: {err}"
        );

        let same_name_other_parent = NameScope {
            id: String::new(),
            name: "worker-7".to_string(),
            depth: 1,
            parent_session_id: None,
            parent_session_path: Some(parent_b.to_string_lossy().to_string()),
        };
        supervisor
            .assert_session_name_available(&same_name_other_parent)
            .await
            .expect("same name under a different parent must be allowed");

        let fresh_same_parent = NameScope {
            id: String::new(),
            name: "worker-64".to_string(),
            depth: 1,
            parent_session_id: None,
            parent_session_path: Some(parent_a.to_string_lossy().to_string()),
        };
        supervisor
            .assert_session_name_available(&fresh_same_parent)
            .await
            .expect("fresh sibling name must succeed");

        for (index, rx) in receivers.iter_mut().enumerate() {
            assert!(
                rx.try_recv().is_err(),
                "worker w-{index} must not receive any get_state RPC during create name check"
            );
        }
    }

    #[tokio::test]
    async fn synchronous_live_rename_updates_name_availability_immediately_without_rpcs() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let parent = dir.path().join("parent.jsonl");
        let worker = resident("w-ren", None);
        {
            let mut desc = worker.descriptor.lock().await;
            desc.create_command
                .rest
                .insert("name".to_string(), json!("old-name"));
            desc.create_command
                .rest
                .insert("rlmDepth".to_string(), json!(1));
            desc.create_command.rest.insert(
                "parentSessionPath".to_string(),
                json!(parent.to_string_lossy()),
            );
        }
        let mut rx = wedged_worker(&worker).await;
        supervisor.registry.insert(Arc::clone(&worker)).await;
        supervisor.roster.lock().unwrap().write_summary(
            json!({
                "activeSessionId": "w-ren",
                "sessionId": "sess-ren",
                "sessionName": "old-name",
                "rlmDepth": 1,
                "parentSessionPath": parent.to_string_lossy(),
            }),
            Some("w-ren"),
            None,
        );

        let rename_response = response_success(
            None,
            "rename",
            Some(json!({
                "sessionName": " new-name ",
                "rosterDeltaSequence": 5,
                "workerInstanceId": "inst-1",
            })),
        );
        supervisor.apply_live_rename_summary("w-ren", &rename_response, " new-name ");

        assert!(
            !supervisor
                .roster
                .lock()
                .unwrap()
                .accept_delta_sequence("w-ren", "inst-1", 4),
            "stale pre-rename delta must be rejected by the watermark fence"
        );

        let new_scope = NameScope {
            id: String::new(),
            name: " new-name ".to_string(),
            depth: 1,
            parent_session_id: None,
            parent_session_path: Some(parent.to_string_lossy().to_string()),
        };
        assert!(
            supervisor
                .assert_session_name_available(&new_scope)
                .await
                .is_err(),
            "renamed live session's exact persisted name must immediately collide"
        );

        let old_scope = NameScope {
            id: String::new(),
            name: "old-name".to_string(),
            depth: 1,
            parent_session_id: None,
            parent_session_path: Some(parent.to_string_lossy().to_string()),
        };
        supervisor
            .assert_session_name_available(&old_scope)
            .await
            .expect("renamed live session's old name must be immediately reusable");

        assert!(
            rx.try_recv().is_err(),
            "name checks must not send any get_state RPCs"
        );
    }

    #[tokio::test]
    async fn partial_roster_row_without_session_name_falls_back_to_worker_descriptor() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let worker = resident("w-partial", None);
        {
            let mut desc = worker.descriptor.lock().await;
            desc.create_command
                .rest
                .insert("name".to_string(), json!("created-name"));
        }
        let mut rx = wedged_worker(&worker).await;
        supervisor.registry.insert(Arc::clone(&worker)).await;
        // Roster row for live worker lacks `sessionName`: fallback must still
        // consult the worker descriptor and reject a duplicate name.
        supervisor.roster.lock().unwrap().write_summary(
            json!({
                "activeSessionId": "w-partial",
                "sessionId": "sess-partial",
                "rlmDepth": 0,
            }),
            Some("w-partial"),
            None,
        );

        let dup_scope = NameScope {
            id: String::new(),
            name: "created-name".to_string(),
            depth: 0,
            parent_session_id: None,
            parent_session_path: None,
        };
        assert!(
            supervisor
                .assert_session_name_available(&dup_scope)
                .await
                .is_err(),
            "partial roster row without sessionName must not mask descriptor name"
        );
        assert!(rx.try_recv().is_err(), "no get_state RPC should be sent");
    }

    #[test]
    fn create_name_scope_prefers_worker_config_over_runtime_metadata() {
        let cmd = DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: None,
            name: Some("worker-x".to_string()),
            config: Some(json!({
                "rlmDepth": 1,
                "parentSessionPath": "/real/parent.jsonl",
            })),
            telemetry_disabled: None,
            runtime_metadata: Some(json!({
                "kind": "subagent",
                "rlmDepth": 2,
                "parentSessionFile": "/spoofed/parent.jsonl",
            })),
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: serde_json::Map::new(),
        };
        let scope = create_name_scope(&cmd, "worker-x");
        assert_eq!(scope.depth, 1);
        assert_eq!(
            scope.parent_session_path.as_deref(),
            Some("/real/parent.jsonl")
        );
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let _first = supervisor
            .reserve_subagent_create_name(&cmd, None)
            .expect("first subagent reservation must succeed");
        let cmd_same_config_other_meta = DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: None,
            name: Some("worker-x".to_string()),
            config: Some(json!({
                "rlmDepth": 1,
                "parentSessionPath": "/real/parent.jsonl",
            })),
            telemetry_disabled: None,
            runtime_metadata: Some(json!({
                "kind": "subagent",
                "rlmDepth": 3,
                "parentSessionFile": "/different-spoofed/parent.jsonl",
            })),
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: serde_json::Map::new(),
        };
        assert!(
            supervisor
                .reserve_subagent_create_name(&cmd_same_config_other_meta, None)
                .is_err(),
            "concurrent subagent create with same config scope must collide on reservation"
        );
    }

    #[tokio::test]
    async fn other_file_rename_saved_session_does_not_overwrite_routed_workers_roster_name() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(supervisor(dir.path()));
        let file_a = dir.path().join("a.jsonl");
        let file_b = dir.path().join("b.jsonl");
        std::fs::write(&file_a, "").expect("write a");
        std::fs::write(&file_b, "").expect("write b");

        let worker_a = resident("w-a", Some(&file_a));
        let _rx = wedged_worker(&worker_a).await;
        supervisor.registry.insert(Arc::clone(&worker_a)).await;
        {
            let mut roster = supervisor.roster.lock().unwrap();
            roster.write_summary(
                json!({
                    "activeSessionId": "w-a",
                    "sessionId": "sess-a",
                    "sessionFile": file_a.to_string_lossy(),
                    "sessionName": "live-a",
                    "rlmDepth": 0,
                }),
                Some("w-a"),
                None,
            );
            roster.write_summary(
                json!({
                    "sessionId": "sess-b",
                    "sessionFile": file_b.to_string_lossy(),
                    "sessionName": "saved-b",
                    "rlmDepth": 0,
                }),
                None,
                None,
            );
        }

        // Worker A renamed saved file B (not its own active file) -> returns success with data=None.
        let mut other_file_resp = response_success(None, "rename_saved_session", None);
        supervisor.apply_rename_saved_session_roster_update(
            "w-a",
            &file_b.to_string_lossy(),
            "renamed-b",
            &mut other_file_resp,
        );
        assert!(other_file_resp.data.is_none());

        // Worker A's live name must stay "live-a", and file B's saved row must become "renamed-b".
        {
            let roster = supervisor.roster.lock().unwrap();
            assert_eq!(
                roster
                    .by_active_session_id("w-a")
                    .and_then(|e| e.summary.get("sessionName"))
                    .and_then(Value::as_str),
                Some("live-a")
            );
            let canon_b = crate::lease::canonical_session_path(&file_b)
                .to_string_lossy()
                .to_string();
            assert_eq!(
                roster
                    .by_session_file(&canon_b)
                    .and_then(|e| e.summary.get("sessionName"))
                    .and_then(Value::as_str),
                Some("renamed-b")
            );
        }

        // Reopening a saved child session with `session_path` and no explicit
        // config/metadata must inherit depth & parent from the saved session.
        let child_file = dir.path().join("child-saved.jsonl");
        std::fs::write(&child_file, "").expect("write child");
        supervisor.roster.lock().unwrap().write_summary(
            json!({
                "sessionId": "sess-child",
                "sessionFile": child_file.to_string_lossy(),
                "sessionName": "old-child",
                "rlmDepth": 1,
                "parentSessionPath": file_a.to_string_lossy(),
            }),
            None,
            None,
        );
        let reopen_cmd = DaemonCommand::Create {
            id: None,
            session_path: Some(child_file.to_string_lossy().to_string()),
            continue_recent: None,
            no_session: None,
            name: Some("live-a".to_string()),
            config: None,
            telemetry_disabled: None,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: serde_json::Map::new(),
        };
        let reopen_scope = supervisor
            .resolved_create_name_scope(&reopen_cmd, "live-a")
            .await;
        assert_eq!(reopen_scope.depth, 1);
        assert_eq!(
            reopen_scope.parent_session_path.as_deref(),
            Some(file_a.to_string_lossy().as_ref())
        );
        // Relative sessionPath with explicit config.cwd + partial parent without rlmDepth
        // must still resolve the saved child's depth.
        let rel_reopen = DaemonCommand::Create {
            id: None,
            session_path: Some("child-saved.jsonl".to_string()),
            continue_recent: None,
            no_session: None,
            name: Some("live-a".to_string()),
            config: Some(json!({
                "cwd": dir.path().to_string_lossy(),
                "parentSessionPath": file_a.to_string_lossy(),
            })),
            telemetry_disabled: None,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: serde_json::Map::new(),
        };
        let rel_scope = supervisor
            .resolved_create_name_scope(&rel_reopen, "live-a")
            .await;
        assert_eq!(rel_scope.depth, 1);
        assert_eq!(
            rel_scope.parent_session_path.as_deref(),
            Some(file_a.to_string_lossy().as_ref())
        );
        // Must not collide with unrelated depth-0 root "live-a".
        supervisor
            .assert_session_name_available(&reopen_scope)
            .await
            .expect("reopened depth-1 child must not collide with depth-0 root name");
    }
}
