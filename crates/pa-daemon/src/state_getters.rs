use serde_json::{json, Value};

use pa_core::models::ModelRegistry;

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

impl Worker {
    pub(crate) fn handle_get_connection_state(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_connection_state") {
            return response;
        }
        let (core, inputs) = self.connection_state_inputs();
        let state = Self::connection_state_locked(&core, inputs);
        drop(core);
        let mut value = serde_json::to_value(&state).unwrap_or(Value::Null);
        value["heartbeat"] = Value::Null;
        response_success(None, "get_connection_state", Some(value))
    }

    pub(crate) async fn handle_get_rlm_children(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_rlm_children") {
            return response;
        }
        let event_sequence = {
            let core = self.core.lock().unwrap();
            core.last_event_sequence
        };
        let mut children = self.engine.rlm_child_snapshots().await;
        let parent_id = {
            let core = self.core.lock().unwrap();
            core.rlm_child_id.clone()
        };
        if let Some(parent_id) = parent_id {
            for child in &mut children {
                child["parentId"] = json!(parent_id);
            }
        }
        response_success(
            None,
            "get_rlm_children",
            Some(json!({ "children": children, "eventSequence": event_sequence })),
        )
    }

    pub(crate) async fn handle_get_semantic_edges(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_semantic_edges") {
            return response;
        }
        let edge_set = self.engine.semantic_edges_export().await;
        let value = serde_json::to_value(&edge_set).unwrap_or_else(|_| json!({ "edges": [] }));
        response_success(None, "get_semantic_edges", Some(value))
    }

    pub(crate) async fn handle_get_context_tree(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_context_tree") {
            return response;
        }
        let (label, context_usage, own_usage, branch_total, session_file, session_id, by_model) = {
            let core = self.core.lock().unwrap();
            let store = core.store.as_ref();
            let label = store
                .and_then(|store| store.session_name().map(str::to_string))
                .unwrap_or_else(|| "main agent".to_string());
            let context_usage = store.and_then(|store| {
                crate::session_stats::store_context_usage(store, self.engine.model_context_window())
            });
            let session_id = store.map(|store| store.session_id().to_string());
            let (own_usage, branch_total, by_model) = match store {
                Some(store) => {
                    let branch = store.branch_bridged();
                    let all_entries = store.entries();
                    let (own_usage, branch_total) =
                        compute_own_and_total_usage(&branch, all_entries);
                    let own_usage_by_model = compute_own_usage_by_model(
                        &branch,
                        all_entries,
                        &own_usage,
                        store.window_boundary_model().as_ref(),
                    );
                    (own_usage, branch_total, own_usage_by_model)
                }
                None => (empty_usage(), empty_usage(), None),
            };
            let session_file = store
                .map(|store| store.path.clone())
                .filter(|path| !path.as_os_str().is_empty());
            (
                label,
                context_usage,
                own_usage,
                branch_total,
                session_file,
                session_id,
                by_model,
            )
        };
        // The root total is the usage ledger's fold (own plus every
        // descendant's), read from disk off the core lock; a pathless
        // session keeps its branch fold.
        let total_usage = match session_file {
            Some(file) => {
                let agent_dir = self.config.agent_dir.clone();
                tokio::task::spawn_blocking(move || {
                    // The spawn ledger the context walk reads.
                    let spawns = std::sync::Arc::new(crate::rlm_ledger::RlmSpawnLedger::new(
                        &agent_dir,
                        &agent_dir.join("sessions"),
                        |_| {},
                    ));
                    crate::usage_ledger::UsageLedger::new(&agent_dir, spawns)
                        .spend(&file)
                        .total
                })
                .await
                .ok()
                .and_then(|total| serde_json::to_value(total).ok())
                .unwrap_or_else(empty_usage)
            }
            None => branch_total,
        };
        let model = self.engine.model_metadata().and_then(|model| {
            Some(json!({
                "provider": model.get("provider")?,
                "id": model.get("id")?,
            }))
        });
        let snapshots = self.engine.rlm_child_snapshots().await;
        let children = self
            .context_tree
            .serve_children(session_id.as_deref(), &snapshots);
        self.poke_context_tree_refresh();
        let mut tree = json!({
            "id": "root",
            "label": label,
            "status": "active",
            "ownUsage": own_usage,
            "totalUsage": total_usage,
            "children": children,
        });
        if let Some(model) = model {
            tree["model"] = model;
        }
        if let Some(usage) = context_usage {
            tree["contextUsage"] = usage;
        }
        if let Some(by_model) = by_model {
            tree["ownUsageByModel"] = json!(by_model);
        }
        response_success(None, "get_context_tree", Some(tree))
    }

    pub(crate) fn poke_context_tree_refresh(&self) {
        let (session_id, session_file) = {
            let core = self.core.lock().unwrap();
            core.store
                .as_ref()
                .map(|store| (store.session_id().to_string(), store.path.clone()))
                .unzip()
        };
        self.context_tree.poke_refresh(
            self.engine.clone(),
            self.config.agent_dir.clone(),
            session_id,
            session_file,
        );
    }

    pub(crate) async fn handle_get_commands(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_commands") {
            return response;
        }
        let commands = self.engine.connection_commands().await;
        response_success(None, "get_commands", Some(json!({ "commands": commands })))
    }

    pub(crate) async fn handle_get_resource_snapshot(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_resource_snapshot") {
            return response;
        }
        let snapshot = self.engine.resource_snapshot().await;
        response_success(None, "get_resource_snapshot", Some(snapshot))
    }

    pub(crate) fn handle_get_session_context(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_session_context") {
            return response;
        }
        let core = self.core.lock().unwrap();
        let Some(store) = core.store.as_ref() else {
            return response_failure(
                None,
                "get_session_context",
                "Session is still initializing",
                None,
            );
        };
        let entries = store.branch_file_entries();
        let context = pa_core::session::build_session_context(&entries, store.leaf_id());
        let messages: Vec<Value> = context
            .messages
            .iter()
            .map(|message| serde_json::to_value(message).unwrap_or(Value::Null))
            .collect();
        response_success(
            None,
            "get_session_context",
            Some(json!({
                "context": {
                    "messages": messages,
                    "thinkingLevel": context.thinking_level,
                    "serviceTier": context.service_tier,
                    "model": context.model.map(|(provider, model_id)| json!({
                        "provider": provider,
                        "modelId": model_id,
                    })),
                }
            })),
        )
    }

    pub(crate) async fn handle_get_system_prompt(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_system_prompt") {
            return response;
        }
        let prompt = self.engine.system_prompt().await;
        match prompt {
            Ok(prompt) => response_success(
                None,
                "get_system_prompt",
                Some(json!({ "systemPrompt": prompt })),
            ),
            Err(error) => response_failure(None, "get_system_prompt", &format!("{error:#}"), None),
        }
    }

    pub(crate) async fn handle_get_tool_definition(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("get_tool_definition") {
            return response;
        }
        let Some(name) = payload.get("name").and_then(Value::as_str) else {
            return response_failure(
                None,
                "get_tool_definition",
                "get_tool_definition requires a name",
                None,
            );
        };
        let definition = self.engine.tool_definition(name).await;
        let mut data = serde_json::Map::new();
        if let Some(definition) = definition {
            data.insert("toolDefinition".to_string(), definition);
        }
        response_success(None, "get_tool_definition", Some(Value::Object(data)))
    }

    pub(crate) fn handle_get_rlm_max_depth_status(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_rlm_max_depth_status") {
            return response;
        }
        response_success(
            None,
            "get_rlm_max_depth_status",
            Some(self.engine.rlm_max_depth_status()),
        )
    }

    pub(crate) fn handle_get_available_models(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_available_models") {
            return response;
        }
        let registry = worker_model_registry(&self.config.agent_dir);
        let models: Vec<Value> = registry
            .get_available()
            .into_iter()
            .filter_map(|model| serde_json::to_value(model).ok())
            .collect();
        response_success(
            None,
            "get_available_models",
            Some(json!({ "models": models })),
        )
    }
}
mod usage;

pub(crate) use usage::{
    compute_own_and_total_usage, compute_own_usage_by_model, empty_usage, worker_model_registry,
};

#[cfg(test)]
mod state_getters_tests;
