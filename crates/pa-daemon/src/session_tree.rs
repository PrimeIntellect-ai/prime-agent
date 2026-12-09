use std::collections::HashMap;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::session_store::{new_entry_id, session_file_name, SessionEntry, SessionFile};
use pa_types::session::FileEntry;

#[derive(Debug, Default)]
pub struct LabelState {
    pub labels: HashMap<String, String>,
    pub timestamps: HashMap<String, String>,
}

impl LabelState {
    pub fn from_entries(entries: &[SessionEntry]) -> Self {
        let mut state = LabelState::default();
        for entry in entries {
            if entry.type_ == "label" {
                let target = entry.fields.get("targetId").and_then(Value::as_str);
                let (Some(target), Some(label)) =
                    (target, entry.fields.get("label").and_then(Value::as_str))
                else {
                    if let Some(target) = target {
                        state.labels.remove(target);
                        state.timestamps.remove(target);
                    }
                    continue;
                };
                state.labels.insert(target.to_string(), label.to_string());
                state
                    .timestamps
                    .insert(target.to_string(), entry.timestamp.clone());
            }
        }
        state
    }
}

#[must_use]
pub fn file_entries(store: &SessionFile) -> Vec<FileEntry> {
    store
        .entries()
        .iter()
        .filter_map(|entry| serde_json::to_value(entry).ok())
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect()
}

#[must_use]
pub fn flat_tree(store: &SessionFile) -> Vec<Value> {
    let labels = LabelState::from_entries(store.entries());
    store
        .entries()
        .iter()
        .map(|entry| {
            let entry = serde_json::to_value(entry).unwrap_or(Value::Null);
            let mut node = json!({ "entry": entry });
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                if let Some(label) = labels.labels.get(id) {
                    node["label"] = json!(label);
                    node["labelTimestamp"] = json!(labels
                        .timestamps
                        .get(id)
                        .map(String::as_str)
                        .unwrap_or_default());
                }
            }
            node
        })
        .collect()
}

#[must_use]
pub fn user_messages_for_forking(store: &SessionFile) -> Vec<Value> {
    store
        .entries()
        .iter()
        .filter(|entry| entry.type_ == "message")
        .filter_map(|entry| entry.fields.get("message"))
        .filter(|message| message_role(message) == Some("user"))
        .filter_map(|message| {
            let text = message_text(message);
            (!text.is_empty())
                .then_some(json!({ "entryId": entry_id_of(store, message), "text": text }))
        })
        .collect()
}

fn entry_id_of(store: &SessionFile, message: &Value) -> String {
    store
        .entries()
        .iter()
        .find(|entry| entry.fields.get("message") == Some(message))
        .map(|entry| entry.id.clone())
        .unwrap_or_default()
}

fn message_role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

impl SessionFile {
    /// # Errors
    pub fn branch_to(&mut self, id: Option<&str>) -> Result<()> {
        match id {
            Some(id) => {
                if self.entry(id).is_none() {
                    return Err(anyhow!("Entry {id} not found"));
                }
                self.set_leaf(Some(id.to_string()));
            }
            None => self.set_leaf(None),
        }
        Ok(())
    }

    /// # Errors
    pub fn append_branch_summary(
        &mut self,
        from_id: Option<&str>,
        summary: &str,
        details: Option<Value>,
        from_hook: Option<bool>,
        usage: Option<Value>,
        model: Option<(&str, &str)>,
    ) -> Result<String> {
        self.branch_to(from_id)?;
        let mut fields = json!({
            "fromId": from_id.unwrap_or("root"),
            "summary": summary,
            "details": details.unwrap_or(Value::Null),
        });
        if let Some(from_hook) = from_hook {
            fields["fromHook"] = json!(from_hook);
        }
        if let Some(usage) = usage {
            fields["usage"] = usage;
        }
        if let Some((provider, model_id)) = model {
            fields["provider"] = json!(provider);
            fields["modelId"] = json!(model_id);
        }
        self.persist_entry("branch_summary", fields)
    }

    /// # Errors
    pub fn append_label_change(&mut self, target_id: &str, label: Option<&str>) -> Result<String> {
        if self.entry(target_id).is_none() {
            return Err(anyhow!("Entry {target_id} not found"));
        }
        let mut fields = json!({ "targetId": target_id });
        match label {
            Some(label) => fields["label"] = json!(label),
            None => fields["label"] = Value::Null,
        }
        self.persist_entry("label", fields)
    }

    #[must_use]
    pub fn branch_file_entries(&self) -> Vec<FileEntry> {
        self.branch()
            .iter()
            .filter_map(|entry| serde_json::to_value(*entry).ok())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect()
    }

    /// # Errors
    pub fn create_branched_file(&self, leaf_id: &str, session_dir: &Path) -> Result<SessionFile> {
        let path = self
            .branch_path_entries(leaf_id)
            .ok_or_else(|| anyhow!("Entry {leaf_id} not found"))?;
        let path_without_labels: Vec<&SessionEntry> =
            path.iter().filter(|entry| entry.type_ != "label").collect();
        let labels = LabelState::from_entries(self.entries());
        let path_ids: Vec<&str> = path_without_labels
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();

        let mut forked = SessionFile::create(
            &self.header.cwd,
            parent_session_of(self),
            self.header.rlm_depth.unwrap_or(0) as u32,
        );
        forked.header.git =
            pa_core::session::manager::capture_git_context(Path::new(&self.header.cwd));
        let file = session_dir.join(session_file_name(forked.session_id()));
        forked.set_path(file);
        forked.trace_upload = self
            .trace_upload
            .as_ref()
            .and_then(|traces| traces.forked(&forked.path));
        if let Some(lease) = &self.lease {
            forked.lease = Some(lease.acquire_target(&forked.path)?);
        }

        for entry in &path_without_labels {
            forked.index_entry((*entry).clone());
        }
        let mut parent = path_without_labels.last().map(|entry| entry.id.clone());
        for id in &path_ids {
            if let Some(label) = labels.labels.get(*id) {
                let entry = SessionEntry {
                    type_: "label".to_string(),
                    id: new_entry_id(&forked.by_id),
                    parent_id: parent.clone(),
                    timestamp: labels
                        .timestamps
                        .get(*id)
                        .cloned()
                        .unwrap_or_else(crate::util::now_iso),
                    fields: json!({ "targetId": id, "label": label }),
                };
                parent = Some(entry.id.clone());
                forked.index_entry(entry);
            }
        }
        forked.hydrate_anthropic_warning_flag();
        forked.rewrite().context("write forked session file")?;
        Ok(forked)
    }

    fn branch_path_entries(&self, leaf_id: &str) -> Option<Vec<SessionEntry>> {
        let mut path = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut current = self.entry(leaf_id).cloned();
        while let Some(entry) = current {
            if !visited.insert(entry.id.clone()) {
                break;
            }
            current = entry
                .parent_id
                .as_deref()
                .and_then(|id| self.entry(id).cloned());
            path.push(entry);
        }
        path.reverse();
        (!path.is_empty()).then_some(path)
    }

    /// # Errors
    pub fn replace_with_branch(&mut self, leaf_id: Option<&str>) -> Result<()> {
        let path: Vec<SessionEntry> = match leaf_id {
            Some(leaf_id) => self
                .branch_path_entries(leaf_id)
                .ok_or_else(|| anyhow!("Entry {leaf_id} not found"))?,
            None => Vec::new(),
        };
        let labels = LabelState::from_entries(self.entries());
        let path_without_labels: Vec<SessionEntry> = path
            .into_iter()
            .filter(|entry| entry.type_ != "label")
            .collect();
        let path_ids: Vec<String> = path_without_labels
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        self.clear_index();
        for entry in path_without_labels {
            self.index_entry(entry);
        }
        let mut parent = self.leaf_id().map(str::to_string);
        for id in &path_ids {
            if let Some(label) = labels.labels.get(id) {
                let entry = SessionEntry {
                    type_: "label".to_string(),
                    id: new_entry_id(&self.by_id),
                    parent_id: parent.clone(),
                    timestamp: labels
                        .timestamps
                        .get(id)
                        .cloned()
                        .unwrap_or_else(crate::util::now_iso),
                    fields: json!({ "targetId": id, "label": label }),
                };
                parent = Some(entry.id.clone());
                self.index_entry(entry);
            }
        }
        self.hydrate_anthropic_warning_flag();
        Ok(())
    }
}

fn parent_session_of(store: &SessionFile) -> Option<&str> {
    (!store.path.as_os_str().is_empty())
        .then(|| store.path.to_str())
        .flatten()
}

#[must_use]
pub fn user_entry_text(entry: &SessionEntry) -> Option<String> {
    if entry.type_ != "message" {
        return None;
    }
    let message = entry.fields.get("message")?;
    if message_role(message) != Some("user") {
        return None;
    }
    Some(message_text(message))
}

#[must_use]
pub fn entry_as_file_entry(entry: &SessionEntry) -> Option<FileEntry> {
    serde_json::to_value(entry)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

#[must_use]
pub fn entry_json(entry: &SessionEntry) -> Value {
    serde_json::to_value(entry).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_entry(store: &mut SessionFile, role: &str, text: &str) -> String {
        store.append_message(&json!({
            "role": role,
            "content": text,
            "timestamp": 0,
        }))
    }

    fn temp_store() -> (tempfile::TempDir, SessionFile) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SessionFile::create("/w", None, 0);
        store.set_path(dir.path().join("s.jsonl"));
        (dir, store)
    }

    #[test]
    fn flat_tree_carries_labels() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        message_entry(&mut store, "assistant", "answer");
        store.append_label_change(&a, Some("checkpoint")).unwrap();
        let flat = flat_tree(&store);
        assert_eq!(flat.len(), store.entries().len());
        let labeled = flat
            .iter()
            .find(|node| node.get("label").is_some())
            .expect("labeled node");
        assert_eq!(labeled["label"], json!("checkpoint"));
        assert_eq!(labeled["entry"]["id"], json!(a));
    }

    #[test]
    fn labels_last_write_wins_and_clears() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        store.append_label_change(&a, Some("one")).unwrap();
        store.append_label_change(&a, Some("two")).unwrap();
        store.append_label_change(&a, None).unwrap();
        let state = LabelState::from_entries(store.entries());
        assert_eq!(state.labels.get(&a), None);
    }

    #[test]
    fn user_messages_for_forking_lists_texted_user_messages() {
        let (_dir, mut store) = temp_store();
        let first = message_entry(&mut store, "user", "first prompt");
        message_entry(&mut store, "assistant", "answer");
        let second = message_entry(&mut store, "user", "second prompt");
        let messages = user_messages_for_forking(&store);
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|m| m.get("entryId").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec![first.as_str(), second.as_str()]);
        assert_eq!(messages[0]["text"], json!("first prompt"));
    }

    #[test]
    fn branch_to_moves_leaf_and_validates() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let b = message_entry(&mut store, "assistant", "answer");
        assert_eq!(store.leaf_id(), Some(b.as_str()));
        store.branch_to(Some(&a)).unwrap();
        assert_eq!(store.leaf_id(), Some(a.as_str()));
        let c = message_entry(&mut store, "user", "second");
        let c_entry = store.entry(&c).unwrap();
        assert_eq!(c_entry.parent_id.as_deref(), Some(a.as_str()));
        assert!(store.branch_to(Some("missing")).is_err());
        store.branch_to(None).unwrap();
        assert_eq!(store.leaf_id(), None);
    }

    #[test]
    fn branch_summary_entry_shape() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let summary = store
            .append_branch_summary(
                Some(&a),
                "explored",
                Some(json!({"readFiles": []})),
                None,
                None,
                None,
            )
            .unwrap();
        let entry = store.entry(&summary).unwrap();
        assert_eq!(entry.type_, "branch_summary");
        assert_eq!(entry.parent_id.as_deref(), Some(a.as_str()));
        assert_eq!(entry.fields["fromId"], json!(a));
        assert_eq!(entry.fields["summary"], json!("explored"));
        assert_eq!(store.leaf_id(), Some(summary.as_str()));
    }

    #[test]
    fn branch_summary_entry_records_the_serving_model() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let summary = store
            .append_branch_summary(
                Some(&a),
                "aux summary",
                None,
                None,
                Some(json!({
                    "input": 50, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 55,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
                })),
                Some(("anthropic", "aux-opus-4")),
            )
            .unwrap();
        let entry = store.entry(&summary).unwrap();
        assert_eq!(entry.fields["provider"], json!("anthropic"));
        assert_eq!(entry.fields["modelId"], json!("aux-opus-4"));
        assert_eq!(entry.fields["usage"]["totalTokens"], json!(55));
    }

    #[test]
    fn fork_file_keeps_path_and_carries_labels() {
        let (dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let _b = message_entry(&mut store, "assistant", "answer");
        let c = message_entry(&mut store, "user", "second");
        store.append_label_change(&a, Some("mark")).unwrap();
        let b = store.branch()[1].id.clone();
        let forked = store.create_branched_file(&b, dir.path()).unwrap();
        assert_ne!(forked.session_id(), store.session_id());
        assert_eq!(
            forked.header.parent_session.as_deref(),
            Some(store.path.to_str().unwrap())
        );
        let types: Vec<&str> = forked.entries().iter().map(|e| e.type_.as_str()).collect();
        assert_eq!(types, vec!["message", "message", "label"]);
        assert_eq!(forked.entries()[2].fields["targetId"], json!(a));
        assert_eq!(forked.leaf_id(), Some(forked.entries()[2].id.as_str()));
        assert!(forked.path.exists());
        let _ = c;
    }

    #[test]
    fn replace_with_branch_swaps_in_memory_entries() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let b = message_entry(&mut store, "assistant", "answer");
        let _c = message_entry(&mut store, "user", "second");
        store.replace_with_branch(Some(&b)).unwrap();
        assert_eq!(store.entries().len(), 2);
        assert_eq!(store.leaf_id(), Some(b.as_str()));
        let _ = a;
    }

    #[test]
    fn forked_stores_hydrate_the_warning_gate_from_their_own_rows() {
        let (dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let _ = a;
        store.mark_anthropic_warning_shown().expect("mark the gate");
        let b = message_entry(&mut store, "assistant", "after the marker");
        assert!(
            store.anthropic_warning_shown(),
            "the live store serves its marked gate"
        );

        let forked = store.create_branched_file(&b, dir.path()).unwrap();
        assert!(
            forked.anthropic_warning_shown(),
            "the fork of a marked path serves the gate its rows carry"
        );
        let text = std::fs::read_to_string(&forked.path).unwrap();
        assert!(
            text.contains("anthropic_subscription_warning_shown"),
            "the forked file carries the marker row: {text}"
        );

        let mut in_memory = store.clone();
        in_memory.replace_with_branch(Some(&b)).unwrap();
        assert!(in_memory.anthropic_warning_shown());

        let a = store.entries()[0].id.clone();
        let forked_above = store.create_branched_file(&a, dir.path()).unwrap();
        assert!(
            !forked_above.anthropic_warning_shown(),
            "a fork cut above the marker answers closed"
        );
    }

    #[test]
    fn file_entries_round_trip() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let entries = file_entries(&store);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id().unwrap(), a);
    }
}
