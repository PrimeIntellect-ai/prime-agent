//! Supervisor `send_message` arm: resolve the source and target workers,
//! refuse self-targeting, then route `worker_deliver_message` to the
//! target with sender info from the source session (agent origin) or the
//! sending client (CLI origin); a non-resident target is woken from the
//! saved-session catalog.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use pa_types::daemon::{DaemonCommand, DaemonWorkerCommand};
use serde_json::{json, Map, Value};

use crate::backpressure::RouteAdmission;
use crate::bots::send::SendError;
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::registry::ResidentWorker;
use crate::supervisor::{RosterFamilySeedOwner, Supervisor};

/// Worker round-trip budget for the sender-summary read and the delivery
/// route (TS `WORKER_REQUEST_TIMEOUT_MS`).
pub(crate) const WORKER_REQUEST_TIMEOUT_MS: u64 = 30_000;

impl Supervisor {
    /// `send_message`: route to the target worker as `worker_deliver_message`;
    /// an unknown target wakes the saved session before the TS error.
    pub(crate) async fn handle_send_message(
        self: &Arc<Self>,
        command_id: &str,
        client_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::SendMessage {
            target_active_session_id,
            message,
            from_active_session_id,
            delivery_mode,
            ..
        } = command
        else {
            return response_failure(Some(command_id), "send_message", "invalid command", None);
        };
        let fail = |error: String| response_failure(Some(command_id), "send_message", &error, None);
        // Source first, like the TS supervisor: an unknown source answers
        // with the same unknown-session error as an unknown target.
        let source = match from_active_session_id {
            Some(source) => match self.registry.resolve(source).await {
                Ok(resident) => Some(resident),
                Err(_) => return fail(format!("Unknown active session: {source}")),
            },
            None => None,
        };
        // A bot target leaves the local worker plane: the message goes
        // over the bot's link, at most once.
        if let Some(bot) = self.bot_target(target_active_session_id) {
            return self
                .send_message_to_bot(
                    command_id,
                    &bot,
                    source.as_ref(),
                    message,
                    delivery_mode.clone(),
                )
                .await;
        }
        // The source summary, once read (the wake reads it for its scope;
        // the sender endpoint reuses it).
        let mut source_summary: Option<Value> = None;
        let target = match self.registry.resolve(target_active_session_id).await {
            Ok(resident) => resident,
            Err(error) => {
                // The wake scope needs the source summary (its cwd filters
                // the catalog's local pass); a woken target is never the
                // source, so the read precedes the self-target guard.
                let wake_source = match &source {
                    Some(source) => match self.source_worker_summary(source).await {
                        Ok(summary) => Some((Arc::clone(source), summary)),
                        Err(error) => return fail(format!("{error:#}")),
                    },
                    None => None,
                };
                let woken_summary = wake_source.as_ref().map(|(_, summary)| summary.clone());
                match self
                    .wake_saved_target(
                        &error,
                        target_active_session_id,
                        wake_source
                            .as_ref()
                            .map(|(resident, summary)| (resident, summary)),
                        None,
                    )
                    .await
                {
                    WakeOutcome::Woken(resident) => {
                        source_summary = woken_summary;
                        resident
                    }
                    WakeOutcome::Unknown => {
                        return fail(format!(
                            "Unknown active session: {target_active_session_id}"
                        ))
                    }
                    WakeOutcome::Failed(error) => return fail(error),
                }
            }
        };
        if source
            .as_ref()
            .is_some_and(|source| Arc::ptr_eq(source, &target))
        {
            return fail("Agent messaging cannot target the sending session".to_string());
        }
        let sender = match &source {
            Some(source) => {
                // The wake already read the summary for its scope; every
                // other path reads it here.
                let summary = match source_summary.take() {
                    Some(summary) => summary,
                    None => match self.source_worker_summary(source).await {
                        Ok(summary) => summary,
                        Err(error) => return fail(format!("{error:#}")),
                    },
                };
                sender_endpoint_from_summary(&summary, client_id)
            }
            // CLI origin: the TS worker attributes client-sent messages to
            // the client id (`createAgentSessionMessageSender`).
            None => json!({ "clientId": client_id }),
        };
        let delivery = DaemonWorkerCommand::WorkerDeliverMessage {
            id: None,
            target_active_session_id: target.worker_id.clone(),
            message: message.clone(),
            sender,
            delivery_mode: delivery_mode.clone(),
            rest: Map::default(),
        };
        let payload = match serde_json::to_value(&delivery) {
            Ok(payload) => payload,
            Err(error) => return fail(format!("invalid delivery command: {error}")),
        };
        let response = self
            .route_command_typed(
                &target,
                "worker_deliver_message",
                payload,
                WORKER_REQUEST_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await;
        match response {
            Ok(response) if response.success => {
                response_success(Some(command_id), "send_message", response.data)
            }
            Ok(response) => fail(
                response
                    .error
                    .unwrap_or_else(|| "delivery failed".to_string()),
            ),
            Err(error) => fail(format!("{error:#}")),
        }
    }

    /// Deliver one owner message to a bot: start the bot if it is paused,
    /// open its link, and send a normal `send_message` to the bot
    /// session. Only the bot's owner (or a client) may
    /// send. The receipt names the bot, not the guest's own ids.
    async fn send_message_to_bot(
        self: &Arc<Self>,
        command_id: &str,
        bot: &crate::bots::BotRecord,
        source: Option<&Arc<ResidentWorker>>,
        message: &str,
        delivery_mode: Option<Value>,
    ) -> DaemonResponse {
        let fail = |error: String| response_failure(Some(command_id), "send_message", &error, None);
        if let Some(source) = source {
            let summary = match self.source_worker_summary(source).await {
                Ok(summary) => summary,
                Err(error) => return fail(format!("{error:#}")),
            };
            if summary.get("sessionId").and_then(Value::as_str)
                != Some(bot.owner_session_id.as_str())
            {
                return fail(format!("Only the owner of bot {} can message it", bot.name));
            }
        }
        let agent_dir = &self.options.agent_dir;
        let manager = match crate::bots::manager_for(agent_dir) {
            Ok(manager) => manager,
            Err(error) => return fail(format!("{error:#}")),
        };
        // A mirrored child row belongs to its parent bot's daemon, which
        // owns its lifecycle: this daemon never resumes or prompts it.
        if !manager.manages(bot) {
            return fail(format!(
                "the bot {} belongs to another bot; its parent bot pauses and resumes it",
                bot.name
            ));
        }
        Self::touch_bot(&bot.bot_id);
        let msg_id = format!("agentmsg_{}", uuid::Uuid::new_v4());
        let began = std::sync::atomic::AtomicBool::new(false);
        // One deadline for wake, link, and send, inside the worker's wait:
        // the worker never gives up on a send that still runs here.
        let sent =
            crate::bots::send::send_within(&began, crate::bots::commands::BOT_DEADLINE, async {
                let record = manager.ensure_running(&bot.bot_id).await.map_err(|error| {
                    SendError::NotDelivered(error.context("the bot could not start"))
                })?;
                if let Some(expired) = manager.login_expired(&record) {
                    return Err(SendError::NotDelivered(anyhow!(expired)));
                }
                let mut client = crate::bots::guest::GuestClient::connect(&manager, &record)
                    .await
                    .map_err(|error| {
                        SendError::NotDelivered(error.context("the bot is unreachable"))
                    })?;
                began.store(true, std::sync::atomic::Ordering::SeqCst);
                let receipt = crate::bots::send::send_message(
                    &mut client,
                    &record.guest_session_id,
                    message,
                    delivery_mode,
                )
                .await?;
                Ok((record, receipt))
            })
            .await;
        // Follow even after a failed send: a bot the send resumed then still
        // gets its reply delivered and its pause re-armed.
        self.follow_bot(&bot.bot_id);
        let (record, receipt) = match sent {
            Ok(sent) => sent,
            Err(error) => return fail(format!("message to bot {}: {error}", bot.name)),
        };
        let field = |name: &str| receipt.get(name).cloned().unwrap_or(Value::Null);
        response_success(
            Some(command_id),
            "send_message",
            Some(json!({
                "id": msg_id,
                "target": {
                    "activeSessionId": record.bot_id,
                    "sessionId": record.bot_id,
                    "sessionName": record.name,
                    "runtimeKind": "bot",
                },
                "deliveryStatus": receipt
                    .get("deliveryStatus")
                    .cloned()
                    .unwrap_or_else(|| json!("queued")),
                "deliveryMode": field("deliveryMode"),
                "deliveredAt": field("deliveredAt"),
                "queuedAt": field("queuedAt"),
            })),
        )
    }

    /// The send source's live session summary (`get_state`), strict: the
    /// read's error fails the send (the roster's `worker_summary` downgrades
    /// instead).
    async fn source_worker_summary(&self, resident: &Arc<ResidentWorker>) -> Result<Value> {
        let state = self
            .route_command_typed(
                resident,
                "get_state",
                json!({}),
                WORKER_REQUEST_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await?;
        if !state.success {
            return Err(anyhow!(
                "{}",
                state
                    .error
                    .unwrap_or_else(|| "source state unavailable".to_string())
            ));
        }
        state
            .data
            .ok_or_else(|| anyhow!("source session state unavailable"))
    }

    /// Wake the saved session an unknown target selector names: catalog-resolve
    /// the selector, reuse a resident worker that already hosts the file, or
    /// spawn one over it.
    pub(crate) async fn wake_saved_target(
        self: &Arc<Self>,
        resolve_error: &anyhow::Error,
        selector: &str,
        source: Option<(&Arc<ResidentWorker>, &Value)>,
        telemetry_disabled: Option<bool>,
    ) -> WakeOutcome {
        let rendered = resolve_error.to_string();
        if !rendered.starts_with("Unknown active session:") {
            return WakeOutcome::Failed(rendered);
        }
        // The catalog scope: the source session's cwd and session dir when
        // agent-origin, the supervisor's defaults otherwise.
        let cwd = source
            .and_then(|(_, summary)| summary.get("cwd"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|dir| dir.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "/".to_string());
        let sessions_dir = match source {
            Some((resident, _)) => {
                let descriptor = resident.descriptor.lock().await;
                descriptor
                    .session_dir
                    .clone()
                    .map(|dir| crate::paths::expand_tilde(&dir))
            }
            None => None,
        };
        let sessions_dir = match sessions_dir {
            Some(result) => match result {
                Ok(dir) => dir,
                Err(error) => return WakeOutcome::Failed(error.to_string()),
            },
            None => match crate::paths::sessions_dir(&self.options.agent_dir) {
                Ok(dir) => dir,
                Err(error) => return WakeOutcome::Failed(error.to_string()),
            },
        };
        // The catalog scans and an archive restore's copy are blocking file I/O.
        let archive_dir = self.options.agent_dir.join("sessions-archive");
        let catalog_selector = selector.to_string();
        let resolved = tokio::task::spawn_blocking(move || {
            crate::session_catalog::resolve_saved_session(
                &sessions_dir,
                &archive_dir,
                &catalog_selector,
                &cwd,
            )
        })
        .await;
        let info = match resolved {
            Ok(Ok(Some(info))) => info,
            // The saved-session catalog misses RLM children (they persist in
            // the parent's session-artifacts tree); the spawn ledger still
            // tracks them, so a child selector falls back to its live edges.
            Ok(Ok(None)) => {
                return match self.wake_ledger_child(selector, telemetry_disabled).await {
                    Some(outcome) => outcome,
                    None => WakeOutcome::Unknown,
                }
            }
            Ok(Err(error)) => return WakeOutcome::Failed(error.to_string()),
            Err(error) => return WakeOutcome::Failed(format!("the saved-session lookup: {error}")),
        };
        let session_path = info.path.to_string_lossy().to_string();
        // Reuse before spawning (TS `createOrReuseWorker`): a resident
        // worker already hosting the file serves the wake.
        if let Some(resident) = self.registry.find_by_session_file(&session_path).await {
            return WakeOutcome::Woken(resident);
        }
        // The wake create: one worker over the saved file (the headless
        // resume path), carrying the session's own cwd. The persisted
        // header depth rides `config.rlmDepth`, the key launch_worker
        // copies into the DURABLE create command's rest where the
        // passivation fence reads it.
        let create = DaemonCommand::Create {
            id: None,
            session_path: Some(session_path.clone()),
            continue_recent: Some(false),
            no_session: None,
            name: None,
            config: Some(json!({ "cwd": info.cwd, "rlmDepth": info.rlm_depth })),
            // The opt-out rides only from a user's own request (an attaching
            // client's); an agent-origin wake inherits the daemon default.
            telemetry_disabled,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: Map::default(),
        };
        // The caller's route budget bounds the WAIT, not the launch (dropping
        // the future skipped the cleanup): the launch detaches, runs to completion.
        let launch = tokio::spawn({
            let supervisor = Arc::clone(self);
            let create = create;
            async move {
                supervisor
                    .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
                    .await
            }
        });
        let launched = tokio::time::timeout(
            std::time::Duration::from_millis(crate::supervisor::ROUTE_TIMEOUT_MS),
            launch,
        )
        .await;
        match launched {
            Ok(Ok(Ok((resident, _create_summary)))) => {
                self.refresh_roster_entry(&resident).await;
                WakeOutcome::Woken(resident)
            }
            Ok(Ok(Err(error))) => {
                // The check-and-launch race: the rival wins the session lease —
                // join its resident instead of failing.
                if let Some(resident) = self.registry.find_by_session_file(&session_path).await {
                    return WakeOutcome::Woken(resident);
                }
                WakeOutcome::Failed(format!("{error:#}"))
            }
            Ok(Err(join_error)) => {
                WakeOutcome::Failed(format!("the revival launch task: {join_error}"))
            }
            Err(_budget) => {
                if let Some(resident) = self.registry.find_by_session_file(&session_path).await {
                    return WakeOutcome::Woken(resident);
                }
                WakeOutcome::Failed(
                    "the revival launch exceeded the route budget; retry the command".to_string(),
                )
            }
        }
    }
}

impl Supervisor {
    /// The deferred ledger fallback for the `send_message` wake: resolve
    /// a selector the saved-session catalog missed against the spawn
    /// ledger's live child edges (the child id, the child's session-id
    /// file stem, or the child's name), then wake one worker over the
    /// child's session file - the daemon-default ledger the spawn
    /// admission appends to (TS `rlmSpawnLedger()`). `None` keeps the
    /// caller's unknown-session error; `Some(Failed)` carries the wake's
    /// own error (an ambiguous selector outranks the miss, like the
    /// catalog's).
    async fn wake_ledger_child(
        self: &Arc<Self>,
        selector: &str,
        telemetry_disabled: Option<bool>,
    ) -> Option<WakeOutcome> {
        let ledger = match self.rlm_spawn_ledger_for(None).await {
            Ok(ledger) => ledger,
            Err(error) => return Some(WakeOutcome::Failed(error.to_string())),
        };
        let edges = match ledger.live_edges() {
            Ok(edges) => edges,
            Err(error) => return Some(WakeOutcome::Failed(error.to_string())),
        };
        let mut matches: Vec<&crate::rlm_ledger::RlmLedgerEdge> = edges
            .iter()
            .filter(|edge| ledger_edge_matches(edge, selector))
            .collect();
        match matches.len() {
            0 => None,
            1 => {
                let edge = matches.pop().expect("one match");
                Some(
                    self.launch_ledger_child_wake(edge, telemetry_disabled)
                        .await,
                )
            }
            _ => Some(WakeOutcome::Failed(format!(
                "Ambiguous session selector \"{selector}\""
            ))),
        }
    }

    /// The `--no-session` tree board (`boardPath`) a woken child replays: its
    /// parent's durable create command carries it, and that parent is
    /// resident, since a worker that holds RLM children never passivates.
    pub(crate) async fn parent_board_path(&self, parent_session_file: &str) -> Option<Value> {
        let parent = self
            .registry
            .find_by_session_file(parent_session_file)
            .await?;
        let descriptor = parent.descriptor.lock().await;
        descriptor.create_command.rest.get("boardPath").cloned()
    }

    /// The ledger-child wake's create config: the child's durable identity
    /// replays — the decision-child flag, the delegation effort the spawn
    /// recorded on the edge (a dropped key would revive the child at the
    /// settings default instead of its configured layer), and the parent
    /// edge a revived decision child's replies route by.
    fn ledger_child_wake_config(
        edge: &crate::rlm_ledger::RlmLedgerEdge,
        cwd: &str,
        depth: u32,
        parent_file: &str,
    ) -> Value {
        let mut config = json!({ "cwd": cwd, "rlmDepth": depth });
        if edge.decision_child {
            config["decisionChild"] = json!(true);
        }
        if let Some(effort) = edge.subagent_effort {
            config["subagentEffort"] = json!(effort.wire_name());
        }
        if !parent_file.is_empty() {
            // The spawn's config carries the parent path into the durable
            // create command's rest (the replay-key list reads it there);
            // the wake keeps that shape so a respawn replays it too.
            config["parentSessionPath"] = json!(parent_file);
        }
        config
    }

    /// Spawn one worker over a ledger child's session file, with the same
    /// concurrent-wake protections as the saved-session wake.
    ///
    /// The fresh create replays the child's durable identity: the ledger
    /// edge's `decisionChild` flag (a dropped flag revives a decision
    /// child as an agent session) and its parent session id
    /// (the parent edge a revived decision child's replies route by — the
    /// live parent id is not durable, so the child targets the parent's
    /// durable session id, which resolves a live parent directly and a
    /// passivated one through its wake).
    async fn launch_ledger_child_wake(
        self: &Arc<Self>,
        edge: &crate::rlm_ledger::RlmLedgerEdge,
        telemetry_disabled: Option<bool>,
    ) -> WakeOutcome {
        let session_file = edge.child.as_str();
        let parent_file = edge.parent.as_str();
        let child_id = edge.child_id.as_str();
        let (cwd, depth) =
            crate::session_store::read_session_info(std::path::Path::new(session_file))
                .map_or_else(
                    || ("/".to_string(), edge.depth),
                    |info| (info.cwd, info.rlm_depth),
                );
        // Reuse before spawning: a concurrent revival may already host the file.
        if let Some(resident) = self.registry.find_by_session_file(session_file).await {
            return WakeOutcome::Woken(resident);
        }
        let parent_session_id = std::path::Path::new(parent_file)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut config = Self::ledger_child_wake_config(edge, &cwd, depth, parent_file);
        if !parent_file.is_empty() {
            if let Some(board_path) = self.parent_board_path(parent_file).await {
                config["boardPath"] = board_path;
            }
        }
        let mut runtime_metadata = json!({ "kind": "subagent", "rlmChildId": child_id });
        if !parent_session_id.is_empty() {
            runtime_metadata["parentSessionId"] = json!(parent_session_id);
        }
        let create = DaemonCommand::Create {
            id: None,
            session_path: Some(session_file.to_string()),
            continue_recent: Some(false),
            no_session: None,
            name: None,
            // The child identity rides `config.rlmDepth` +
            // `runtime_metadata.rlmChildId` — the keys launch_worker copies
            // into the DURABLE create command's rest, which the passivation
            // fence reads; without them the revived child's fence sees a
            // root and never re-passivates.
            config: Some(config),
            telemetry_disabled,
            runtime_metadata: Some(runtime_metadata),
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: Map::default(),
        };
        // The launch is DETACHED and bounded only by the caller's wait:
        // dropping the future at the budget skipped launch_worker's own
        // cleanup and left a half-registered resident.
        let launch = tokio::spawn({
            let supervisor = Arc::clone(self);
            let create = create;
            async move {
                supervisor
                    .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
                    .await
            }
        });
        let launched = tokio::time::timeout(
            std::time::Duration::from_millis(crate::supervisor::ROUTE_TIMEOUT_MS),
            launch,
        )
        .await;
        match launched {
            Ok(Ok(Ok((resident, _create_summary)))) => {
                self.refresh_roster_entry(&resident).await;
                WakeOutcome::Woken(resident)
            }
            Ok(Ok(Err(error))) => {
                // The check-and-launch race: the rival wins the lease — join
                // its resident instead of failing.
                if let Some(resident) = self.registry.find_by_session_file(session_file).await {
                    return WakeOutcome::Woken(resident);
                }
                WakeOutcome::Failed(format!("{error:#}"))
            }
            Ok(Err(join_error)) => {
                WakeOutcome::Failed(format!("the revival launch task: {join_error}"))
            }
            Err(_budget) => {
                if let Some(resident) = self.registry.find_by_session_file(session_file).await {
                    return WakeOutcome::Woken(resident);
                }
                WakeOutcome::Failed(
                    "the revival launch exceeded the route budget; retry the command".to_string(),
                )
            }
        }
    }
}

/// Whether a ledger child edge answers a wake selector: by its recorded
/// name, its RLM child id, or its persisted session id (the file stem).
fn ledger_edge_matches(edge: &crate::rlm_ledger::RlmLedgerEdge, selector: &str) -> bool {
    edge.name == selector
        || edge.child_id == selector
        || std::path::Path::new(&edge.child)
            .file_stem()
            .is_some_and(|stem| stem == selector)
}

/// Sender endpoint for an agent-origin message: the source session's live
/// summary.
fn sender_endpoint_from_summary(summary: &Value, client_id: &str) -> Value {
    let mut sender = json!({
        "activeSessionId": summary
            .get("activeSessionId")
            .or_else(|| summary.get("id"))
            .cloned()
            .unwrap_or(Value::Null),
        "sessionId": summary.get("sessionId").cloned().unwrap_or(Value::Null),
        "runtimeKind": summary
            .get("runtimeKind")
            .cloned()
            .unwrap_or(json!("top-level")),
        "clientId": client_id,
    });
    if let Some(name) = summary.get("sessionName").and_then(Value::as_str) {
        if !name.is_empty() {
            sender["sessionName"] = json!(name);
        }
    }
    // The durable parent edge rides the supervisor-routed endpoint too, so
    // the receiving session can label the delivery by its TRUE relationship.
    for field in [
        "parentActiveSessionId",
        "parentSessionId",
        "parentSessionPath",
    ] {
        if let Some(value) = summary
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            sender[field] = json!(value);
        }
    }
    sender
}

/// The wake outcome for an unknown `send_message` target.
pub(crate) enum WakeOutcome {
    /// The saved session was woken (or reused); the resident serves it.
    Woken(Arc<ResidentWorker>),
    /// No saved session matched: the caller answers with the TS
    /// unknown-session error.
    Unknown,
    /// The wake itself failed; the error is final.
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ResidentWorker;
    use crate::supervisor::SupervisorOptions;
    use pa_types::daemon::{
        DaemonWorkerDescriptor, DaemonWorkerLifecycle, DurableDaemonCreateCommand,
    };

    /// The ledger-child wake replays the spawn's delegation effort from the
    /// edge: a revived child keeps its prompt layer instead of falling
    /// back to the settings default (the pre-fix exposure).
    #[test]
    fn the_ledger_child_wake_config_replays_the_effort() {
        let edge = |effort| crate::rlm_ledger::RlmLedgerEdge {
            child_id: "sub-1".to_string(),
            parent: "/agent/sessions/parent.jsonl".to_string(),
            child: "/agent/sessions/child.jsonl".to_string(),
            depth: 1,
            name: "child".to_string(),
            deleted: None,
            deleted_usage: None,
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: effort,
        };
        let config = Supervisor::ledger_child_wake_config(
            &edge(Some(pa_types::ai::SubagentEffort::Low)),
            "/c",
            1,
            "/agent/sessions/parent.jsonl",
        );
        assert_eq!(config["subagentEffort"], json!("low"));
        assert_eq!(
            config["parentSessionPath"],
            json!("/agent/sessions/parent.jsonl")
        );
        // An edge without the recorded effort (a pre-field record) sends no
        // key: the revived child resolves the current settings default.
        let config = Supervisor::ledger_child_wake_config(&edge(None), "/c", 1, "");
        assert!(config.get("subagentEffort").is_none());
        assert!(config.get("parentSessionPath").is_none());
    }

    #[test]
    fn sender_endpoint_carries_the_durable_parent_edge() {
        let sender = sender_endpoint_from_summary(
            &json!({
                "activeSessionId": "ddd444",
                "sessionId": "sess-kid",
                "sessionName": "kid",
                "runtimeKind": "subagent",
                "parentActiveSessionId": "aaa111",
                "parentSessionId": "sess-a",
                "parentSessionPath": "/agent/sessions/sess-a.jsonl",
            }),
            "client-1",
        );
        assert_eq!(sender["parentActiveSessionId"], "aaa111");
        assert_eq!(sender["parentSessionId"], "sess-a");
        assert_eq!(sender["parentSessionPath"], "/agent/sessions/sess-a.jsonl");

        let root = sender_endpoint_from_summary(
            &json!({
                "activeSessionId": "aaa111",
                "sessionId": "sess-a",
                "runtimeKind": "top-level",
                "parentActiveSessionId": "",
            }),
            "client-1",
        );
        assert!(root.get("parentSessionId").is_none());
        assert!(root.get("parentSessionPath").is_none());
        assert!(root.get("parentActiveSessionId").is_none());
    }

    fn resident(worker_id: &str) -> Arc<ResidentWorker> {
        ResidentWorker::new(
            worker_id.to_string(),
            DaemonWorkerDescriptor {
                version: 2,
                worker_id: worker_id.to_string(),
                pid: 1,
                process_start_id: None,
                socket_path: "/w.sock".to_string(),
                recovery_journal_path: "/w.jsonl".to_string(),
                orphan_process_journal_path: None,
                supervisor_socket_path: "/s.sock".to_string(),
                authentication_token: "t".to_string(),
                worker_instance_id: None,
                root_active_session_id: worker_id.to_string(),
                owner_client_id: None,
                root_session_id: None,
                session_file: Some("/sessions/some-session.jsonl".to_string()),
                session_dir: None,
                telemetry_disabled: None,
                created_at: "t".to_string(),
                updated_at: "t".to_string(),
                lifecycle: DaemonWorkerLifecycle::Ready,
                create_command: DurableDaemonCreateCommand {
                    session_path: None,
                    no_session: None,
                    rest: Map::default(),
                },
                consecutive_failures: 0,
                stop_requested_at: None,
                archive_on_stop: None,
                last_failure_at: None,
                last_error: None,
                rest: Map::default(),
            },
            std::path::PathBuf::from("/d.json"),
        )
    }

    fn supervisor() -> Arc<Supervisor> {
        let dir = tempfile::TempDir::new().unwrap();
        Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("s.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .unwrap(),
        )
    }

    fn send_command(target: &str, from: Option<&str>) -> DaemonCommand {
        DaemonCommand::SendMessage {
            id: Some("m1".to_string()),
            target_active_session_id: target.to_string(),
            message: "hello".to_string(),
            from_active_session_id: from.map(str::to_string),
            agent_origin: None,
            delivery_mode: None,
            rest: Map::default(),
        }
    }

    #[tokio::test]
    async fn unknown_target_answers_with_the_ts_error() {
        let supervisor = supervisor();
        let response = supervisor
            .handle_send_message("m1", "cli-1", &send_command("no-such-session", None))
            .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(response.id.as_deref(), Some("m1"));
        assert_eq!(response.command, "send_message");
        assert_eq!(
            response.error.as_deref(),
            Some("Unknown active session: no-such-session")
        );
    }

    #[tokio::test]
    async fn unknown_source_fails_like_the_ts_source_lookup() {
        let supervisor = supervisor();
        supervisor.registry.insert(resident("target-1")).await;
        let response = supervisor
            .handle_send_message("m1", "cli-1", &send_command("target-1", Some("ghost")))
            .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(
            response.error.as_deref(),
            Some("Unknown active session: ghost")
        );
    }

    #[tokio::test]
    async fn self_target_is_refused() {
        let supervisor = supervisor();
        supervisor.registry.insert(resident("solo-1")).await;
        let response = supervisor
            .handle_send_message("m1", "cli-1", &send_command("solo-1", Some("solo-1")))
            .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(
            response.error.as_deref(),
            Some("Agent messaging cannot target the sending session")
        );
    }

    #[tokio::test]
    async fn ambiguous_saved_selector_carries_the_catalog_error() {
        let supervisor = supervisor();
        let sessions = crate::paths::sessions_dir(&supervisor.options.agent_dir).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        for _ in 0..2 {
            let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
            session.append_session_info("twin");
            session.set_path(sessions.join(format!("{}.jsonl", session.session_id())));
            session.rewrite().unwrap();
        }
        let response = supervisor
            .handle_send_message("m1", "cli-1", &send_command("twin", None))
            .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(
            response.error.as_deref(),
            Some("Ambiguous session selector \"twin\"")
        );
    }

    #[test]
    fn ledger_edges_match_by_name_child_id_and_session_id() {
        let edge = crate::rlm_ledger::RlmLedgerEdge {
            child_id: "sub-kid1".to_string(),
            parent: "/sessions/parent.jsonl".to_string(),
            child: "/artifacts/parent/sub-kid1/sess-kid.jsonl".to_string(),
            depth: 1,
            name: "kid".to_string(),
            deleted: None,
            deleted_usage: None,
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: None,
        };
        for selector in ["kid", "sub-kid1", "sess-kid"] {
            assert!(ledger_edge_matches(&edge, selector), "{selector}");
        }
        assert!(!ledger_edge_matches(&edge, "ki"));
        assert!(!ledger_edge_matches(&edge, "parent.jsonl"));
    }

    #[tokio::test]
    async fn delivery_routes_worker_deliver_message_to_the_target() {
        let supervisor = supervisor();
        supervisor.registry.insert(resident("target-1")).await;
        let response = supervisor
            .handle_send_message("m1", "cli-1", &send_command("target-1", None))
            .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(
            response.error.as_deref(),
            Some("Session worker is not connected")
        );
    }
}
