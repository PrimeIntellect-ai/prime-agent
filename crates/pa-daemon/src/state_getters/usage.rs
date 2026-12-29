//! The usage math: the model registry resolution the create path shares, the TS
//! `Usage` wire shape (`empty_usage`), the typed add/subtract folds, and the
//! own/total + by-model attribution computations.
use super::{json, ModelRegistry, Value};

/// The worker's model registry (auth storage + `models.json`).
pub(crate) fn worker_model_registry(agent_dir: &std::path::Path) -> ModelRegistry {
    let auth = pa_core::auth::AuthStorage::create(agent_dir);
    ModelRegistry::create(auth, agent_dir.join("models.json"))
}

/// The TS `Usage` wire shape (the TS `emptyUsage`).
pub(crate) fn empty_usage() -> Value {
    json!({
        "input": 0,
        "output": 0,
        "cacheRead": 0,
        "cacheWrite": 0,
        "totalTokens": 0,
        "cost": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0,
            "total": 0,
        },
    })
}

/// Integer-token + float-cost accumulator used by the Value folds below.
///
/// The TS `addAssistantUsage`/`subtractAssistantUsage` folds boxed one
/// `Number` per field per entry through `serde_json::Value`; the typed
/// accumulator reads fields from the inputs with `.get()` and only converts
/// to `Value` once at the end. `folded` preserves the wire quirk where
/// `empty_usage()` serializes costs as integer `0` while a touched total
/// serializes them as the folded `f64`.
#[derive(Default, Clone, Copy)]
struct UsageTotals {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    total_tokens: u64,
    cost_input: f64,
    cost_output: f64,
    cost_cache_read: f64,
    cost_cache_write: f64,
    cost_total: f64,
    folded: bool,
}

fn u64_field(value: &Value, field: &str) -> u64 {
    value.get(field).and_then(Value::as_u64).unwrap_or(0)
}

fn cost_field(usage: &Value, field: &str) -> f64 {
    usage
        .get("cost")
        .and_then(|cost| cost.get(field))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

impl UsageTotals {
    /// Parse a `Value`-shaped usage block into the typed accumulator; used
    /// by the by-model reconciliation to compare against the already-emitted
    /// own-usage value.
    fn from_value(usage: &Value) -> Self {
        Self {
            input: u64_field(usage, "input"),
            output: u64_field(usage, "output"),
            cache_read: u64_field(usage, "cacheRead"),
            cache_write: u64_field(usage, "cacheWrite"),
            total_tokens: u64_field(usage, "totalTokens"),
            cost_input: cost_field(usage, "input"),
            cost_output: cost_field(usage, "output"),
            cost_cache_read: cost_field(usage, "cacheRead"),
            cost_cache_write: cost_field(usage, "cacheWrite"),
            cost_total: cost_field(usage, "total"),
            folded: true,
        }
    }

    /// TS `addAssistantUsage`: fold one `Value`-shaped usage block in.
    fn add_value(&mut self, usage: &Value) {
        self.folded = true;
        self.input = self.input.saturating_add(u64_field(usage, "input"));
        self.output = self.output.saturating_add(u64_field(usage, "output"));
        self.cache_read = self
            .cache_read
            .saturating_add(u64_field(usage, "cacheRead"));
        self.cache_write = self
            .cache_write
            .saturating_add(u64_field(usage, "cacheWrite"));
        self.total_tokens = self
            .total_tokens
            .saturating_add(u64_field(usage, "totalTokens"));
        self.cost_input += cost_field(usage, "input");
        self.cost_output += cost_field(usage, "output");
        self.cost_cache_read += cost_field(usage, "cacheRead");
        self.cost_cache_write += cost_field(usage, "cacheWrite");
        self.cost_total += cost_field(usage, "total");
    }

    /// Fold a typed `Usage` block in; used for the billed-row path so the
    /// typed row never round-trips through a `Value` just to be re-parsed.
    fn add_typed(&mut self, usage: &pa_types::ai::Usage) {
        self.folded = true;
        self.input = self.input.saturating_add(usage.input);
        self.output = self.output.saturating_add(usage.output);
        self.cache_read = self.cache_read.saturating_add(usage.cache_read);
        self.cache_write = self.cache_write.saturating_add(usage.cache_write);
        self.total_tokens = self.total_tokens.saturating_add(usage.total_tokens);
        self.cost_input += usage.cost.input.as_f64();
        self.cost_output += usage.cost.output.as_f64();
        self.cost_cache_read += usage.cost.cache_read.as_f64();
        self.cost_cache_write += usage.cost.cache_write.as_f64();
        self.cost_total += usage.cost.total.as_f64();
    }

    /// TS `subtractAssistantUsage`: remove one `Value`-shaped usage block,
    /// clamping at zero (absorbs attribution drift).
    fn subtract_value(&mut self, usage: &Value) {
        self.folded = true;
        self.input = self.input.saturating_sub(u64_field(usage, "input"));
        self.output = self.output.saturating_sub(u64_field(usage, "output"));
        self.cache_read = self
            .cache_read
            .saturating_sub(u64_field(usage, "cacheRead"));
        self.cache_write = self
            .cache_write
            .saturating_sub(u64_field(usage, "cacheWrite"));
        self.total_tokens = self
            .total_tokens
            .saturating_sub(u64_field(usage, "totalTokens"));
        self.cost_input = (self.cost_input - cost_field(usage, "input")).max(0.0);
        self.cost_output = (self.cost_output - cost_field(usage, "output")).max(0.0);
        self.cost_cache_read = (self.cost_cache_read - cost_field(usage, "cacheRead")).max(0.0);
        self.cost_cache_write = (self.cost_cache_write - cost_field(usage, "cacheWrite")).max(0.0);
        self.cost_total = (self.cost_total - cost_field(usage, "total")).max(0.0);
    }

    /// Fold another accumulator into this one (the by-model reconciliation's
    /// sum of its bucket totals).
    fn add_totals(&mut self, other: &UsageTotals) {
        if !other.folded {
            return;
        }
        self.folded = true;
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cost_input += other.cost_input;
        self.cost_output += other.cost_output;
        self.cost_cache_read += other.cost_cache_read;
        self.cost_cache_write += other.cost_cache_write;
        self.cost_total += other.cost_total;
    }

    /// Convert to the TS `Usage` wire shape: an unfolded total serializes
    /// its costs as integer `0` (`empty_usage()`); any fold emits them as
    /// their `f64` running value.
    fn to_value(self) -> Value {
        if !self.folded {
            return empty_usage();
        }
        json!({
            "input": self.input,
            "output": self.output,
            "cacheRead": self.cache_read,
            "cacheWrite": self.cache_write,
            "totalTokens": self.total_tokens,
            "cost": {
                "input": self.cost_input,
                "output": self.cost_output,
                "cacheRead": self.cost_cache_read,
                "cacheWrite": self.cost_cache_write,
                "total": self.cost_total,
            },
        })
    }
}

/// The attribution rows own usage counts, each id once: a retried durable
/// append can land the same id twice (bytes written, fsync errored), and the
/// second row must not subtract its batch again. First occurrence wins; a row
/// without an id carries no identity to dedupe by.
fn unique_attribution_rows(
    all_entries: &[crate::session_store::SessionEntry],
) -> impl Iterator<Item = &crate::session_store::SessionEntry> + '_ {
    let mut seen = std::collections::HashSet::new();
    all_entries.iter().filter(move |entry| {
        entry.type_ == "child_usage_attributed"
            && (entry.id.is_empty() || seen.insert(entry.id.clone()))
    })
}

/// The branch's cumulative assistant usage (`totalUsage`) minus the child
/// usage attributions targeting those assistants (`ownUsage`). Totals stay
/// cumulative across compactions — compaction shrinks the context, not the spend.
pub(crate) fn compute_own_and_total_usage(
    branch: &[&crate::session_store::SessionEntry],
    all_entries: &[crate::session_store::SessionEntry],
) -> (Value, Value) {
    let mut total = UsageTotals::default();
    let mut branch_assistant_ids = std::collections::HashSet::new();
    for entry in branch {
        if entry.type_ == "message" {
            let Some(message) = entry.fields.get("message") else {
                continue;
            };
            if message.get("role").and_then(Value::as_str) == Some("assistant") {
                branch_assistant_ids.insert(entry.id.clone());
                if let Some(usage) = message.get("usage") {
                    total.add_value(usage);
                }
            }
        } else if let Some(row) = crate::session_usage::billed_store_row(entry) {
            total.add_typed(&row.usage);
        }
    }
    let mut own = total;
    for entry in unique_attribution_rows(all_entries) {
        let Some(target_id) = entry.fields.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        if branch_assistant_ids.contains(target_id) {
            if let Some(child_usage) = entry.fields.get("childUsage") {
                own.subtract_value(child_usage);
            }
        }
    }
    (own.to_value(), total.to_value())
}

/// The branch's own usage broken down by serving model. Assistant rows fold on
/// the model on their envelope; summary rows fold on the model their entry
/// records (TS #2411's auxiliary routing), else the `model_change` timeline
/// (seeded on a windowed load with the boundary model). `None` when any
/// usage-carrying row resolves to no model or the buckets cannot reconcile
/// with `own_usage` (a partial breakdown would not add up).
pub(crate) fn compute_own_usage_by_model(
    branch: &[&crate::session_store::SessionEntry],
    all_entries: &[crate::session_store::SessionEntry],
    own_usage: &Value,
    initial_model: Option<&(String, String)>,
) -> Option<Vec<Value>> {
    // The buckets in first-seen order: JSON arrays keep the fold order,
    // so the display renders the model the session started on first.
    let mut order: Vec<(String, String)> = Vec::new();
    let mut position: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    let mut buckets: Vec<UsageTotals> = Vec::new();
    // The branch's model timeline seeded with the retained-window boundary's
    // model on a windowed load (a full history keeps `None` so a foreign file
    // omits the breakdown), plus the assistant id -> bucket map.
    let mut current: Option<(String, String)> = initial_model.cloned();
    let mut assistant_buckets: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    let mut unresolved = false;
    let mut bucket_for =
        |key: Option<(String, String)>, buckets: &mut Vec<UsageTotals>| -> Option<usize> {
            let key = key?;
            let at = *position.entry(key.clone()).or_insert_with(|| {
                order.push(key);
                buckets.push(UsageTotals::default());
                buckets.len() - 1
            });
            Some(at)
        };
    for entry in branch {
        match entry.type_.as_str() {
            "model_change" => {
                let provider = entry
                    .fields
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let model_id = entry
                    .fields
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                current = (!provider.is_empty() && !model_id.is_empty())
                    .then(|| (provider.to_string(), model_id.to_string()));
            }
            "message" => {
                let Some(message) = entry.fields.get("message") else {
                    continue;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let usage = message.get("usage");
                if usage.is_none() {
                    // An assistant row without usage bills nothing; an attribution
                    // targeting it subtracts from a zero base.
                    continue;
                }
                // The serving model on the envelope outranks the timeline
                // (the row is the request's own record).
                let provider = message
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let model_id = message
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = (!provider.is_empty() && !model_id.is_empty())
                    .then(|| (provider.to_string(), model_id.to_string()))
                    .or(current.clone());
                match bucket_for(key, &mut buckets) {
                    Some(at) => {
                        buckets[at].add_value(usage.expect("checked"));
                        assistant_buckets.insert(entry.id.as_str(), at);
                    }
                    None => unresolved = true,
                }
            }
            _ => {
                let Some(row) = crate::session_usage::billed_store_row(entry) else {
                    continue;
                };
                // A billed row's recorded serving model (TS #2411's auxiliary routing)
                // outranks the timeline: the timeline names the current model, not the one billed.
                match bucket_for(row.model.or_else(|| current.clone()), &mut buckets) {
                    Some(at) => buckets[at].add_typed(&row.usage),
                    None => unresolved = true,
                }
            }
        }
    }
    if unresolved {
        return None;
    }
    for entry in unique_attribution_rows(all_entries) {
        let Some(target_id) = entry.fields.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        let (Some(at), Some(child_usage)) = (
            assistant_buckets.get(target_id).copied(),
            entry.fields.get("childUsage"),
        ) else {
            continue;
        };
        buckets[at].subtract_value(child_usage);
    }
    // Reconciliation: the buckets must sum to the node's own usage (tokens
    // exactly, costs last-ulp drift). An attribution larger than its target
    // row's bucket would overstate the buckets — omit the breakdown then.
    let mut summed = UsageTotals::default();
    for bucket in &buckets {
        summed.add_totals(bucket);
    }
    let own_parsed = UsageTotals::from_value(own_usage);
    if summed.input != own_parsed.input
        || summed.output != own_parsed.output
        || summed.cache_read != own_parsed.cache_read
        || summed.cache_write != own_parsed.cache_write
        || summed.total_tokens != own_parsed.total_tokens
    {
        return None;
    }
    let cost_drift =
        |summed: f64, own: f64| -> bool { (summed - own).abs() > 1e-9 * (1.0 + summed.max(own)) };
    if cost_drift(summed.cost_input, own_parsed.cost_input)
        || cost_drift(summed.cost_output, own_parsed.cost_output)
        || cost_drift(summed.cost_cache_read, own_parsed.cost_cache_read)
        || cost_drift(summed.cost_cache_write, own_parsed.cost_cache_write)
        || cost_drift(summed.cost_total, own_parsed.cost_total)
    {
        return None;
    }
    Some(
        order
            .into_iter()
            .zip(buckets)
            .map(|((provider, model_id), bucket)| {
                json!({ "provider": provider, "id": model_id, "ownUsage": bucket.to_value() })
            })
            .collect(),
    )
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn own_usage_subtracts_child_attributions() {
        let assistant = json!({
            "type": "message", "id": "m1",
            "message": {
                "role": "assistant", "content": "text",
                "usage": {
                    "input": 100, "output": 10, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 110,
                    "cost": { "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0, "total": 3 },
                },
            },
        });
        let attribution = json!({
            "type": "child_usage_attributed", "id": "a1",
            "targetId": "m1",
            "childUsage": {
                "input": 40, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": 45,
                "cost": { "input": 0.5, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": 1.5 },
            },
        });
        let entry = |value: &Value, id: &str| crate::session_store::SessionEntry {
            type_: value["type"].as_str().expect("type").to_string(),
            id: id.to_string(),
            parent_id: None,
            timestamp: "2024-01-01T00:00:00.000Z".to_string(),
            fields: value
                .as_object()
                .expect("object")
                .clone()
                .into_iter()
                .collect(),
        };
        let assistant_entry = entry(&assistant, "m1");
        let entries = vec![
            assistant_entry.clone(),
            entry(&attribution, "a1"),
            entry(&attribution, "a2"),
        ];
        let branch_refs: Vec<&crate::session_store::SessionEntry> = entries.iter().collect();
        let (own, total) = compute_own_and_total_usage(&branch_refs, &entries);
        assert_eq!(total["input"], json!(100));
        assert_eq!(total["totalTokens"], json!(110));
        assert_eq!(own["input"], json!(20), "two attributions subtract twice");
        // Subtraction clamps at zero instead of going negative (TS attribution-drift guard).
        let entries_more = vec![
            assistant_entry,
            entry(&attribution, "a1"),
            entry(&attribution, "a2"),
            entry(&attribution, "a3"),
            entry(&attribution, "a4"),
            entry(&attribution, "a5"),
        ];
        let branch_refs_more: Vec<&crate::session_store::SessionEntry> =
            entries_more.iter().collect();
        let (own, _) = compute_own_and_total_usage(&branch_refs_more, &entries_more);
        assert_eq!(own["input"], json!(0));
        assert_eq!(own["cost"]["total"].as_f64(), Some(0.0));
    }

    /// A duplicated attribution id — a retried durable append whose bytes
    /// landed but whose fsync errored — is subtracted once: own usage keeps
    /// one batch, the total keeps its last-wins aggregate.
    #[test]
    fn a_duplicated_attribution_id_is_subtracted_once() {
        let assistant = json!({
            "type": "message", "id": "m1",
            "message": {
                "role": "assistant", "content": "text",
                "usage": {
                    "input": 100, "output": 10, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 110,
                    "cost": { "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0, "total": 3 },
                },
            },
        });
        let attribution = json!({
            "type": "child_usage_attributed", "id": "a1",
            "targetId": "m1",
            "childUsage": {
                "input": 40, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": 45,
                "cost": { "input": 0.5, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": 1.5 },
            },
        });
        let entry = |value: &Value, id: &str| crate::session_store::SessionEntry {
            type_: value["type"].as_str().expect("type").to_string(),
            id: id.to_string(),
            parent_id: None,
            timestamp: "2024-01-01T00:00:00.000Z".to_string(),
            fields: value
                .as_object()
                .expect("object")
                .clone()
                .into_iter()
                .collect(),
        };
        // The retry's second row carries the same id and the same bytes.
        let entries = vec![
            entry(&assistant, "m1"),
            entry(&attribution, "a1"),
            entry(&attribution, "a1"),
        ];
        let branch: Vec<&crate::session_store::SessionEntry> = entries.iter().collect();
        let (own, total) = compute_own_and_total_usage(&branch, &entries);
        assert_eq!(total["input"], json!(100));
        assert_eq!(own["input"], json!(60), "the duplicated id subtracts once");
        assert_eq!(own["cost"]["total"].as_f64(), Some(1.5));
    }

    /// A `branch_summary` row served by an auxiliary model (TS #2411) and a
    /// `model_usage` row bill on the model their entry records, not the
    /// timeline's current model.
    #[test]
    fn billed_rows_bill_on_the_row_recorded_model() {
        let entry = |value: &Value, id: &str| crate::session_store::SessionEntry {
            type_: value["type"].as_str().expect("type").to_string(),
            id: id.to_string(),
            parent_id: None,
            timestamp: "2024-01-01T00:00:00.000Z".to_string(),
            fields: value
                .as_object()
                .expect("object")
                .clone()
                .into_iter()
                .collect(),
        };
        let usage = |input: u64, output: u64| {
            json!({
                "input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": input + output,
                "cost": {"input": 0.1, "output": 0.2, "cacheRead": 0, "cacheWrite": 0, "total": 0.3},
            })
        };
        let entries = vec![
            entry(
                &json!({"type": "model_change", "provider": "openai", "modelId": "gpt-a"}),
                "m0",
            ),
            entry(
                &json!({
                    "type": "message",
                    "message": {"role": "assistant", "content": "on it", "provider": "openai", "model": "gpt-a", "usage": usage(100, 10)},
                }),
                "e1",
            ),
            entry(
                &json!({
                    "type": "branch_summary",
                    "summary": "explored",
                    "usage": usage(50, 5),
                    "provider": "anthropic",
                    "modelId": "aux-opus-4",
                }),
                "b1",
            ),
            entry(
                &json!({
                    "type": "custom",
                    "customType": "model_usage",
                    "data": {"source": "side_question", "provider": "openai", "modelId": "gpt-b", "usage": usage(20, 2)},
                }),
                "u1",
            ),
        ];
        let branch: Vec<&crate::session_store::SessionEntry> = entries.iter().collect();
        let (own, _) = compute_own_and_total_usage(&branch, &entries);
        assert_eq!(own["totalTokens"], json!(110 + 55 + 22));
        let breakdown =
            compute_own_usage_by_model(&branch, &entries, &own, None).expect("resolved");
        assert_eq!(breakdown.len(), 3);
        assert_eq!(breakdown[0]["provider"], json!("openai"));
        assert_eq!(breakdown[0]["id"], json!("gpt-a"));
        assert_eq!(breakdown[0]["ownUsage"]["totalTokens"], json!(110));
        // The auxiliary summary lands on the routed model's bucket, not the timeline's model.
        assert_eq!(breakdown[1]["provider"], json!("anthropic"));
        assert_eq!(breakdown[1]["id"], json!("aux-opus-4"));
        assert_eq!(breakdown[1]["ownUsage"]["totalTokens"], json!(55));
        assert_eq!(breakdown[2]["id"], json!("gpt-b"));
        assert_eq!(breakdown[2]["ownUsage"]["totalTokens"], json!(22));
    }

    /// A windowed load seeds the timeline with the retained-window boundary's
    /// model; without a seed (a full-history foreign file) the breakdown stays omitted.
    #[test]
    fn window_seed_resolves_rows_before_the_first_model_change() {
        let entry = |value: &Value, id: &str| crate::session_store::SessionEntry {
            type_: value["type"].as_str().expect("type").to_string(),
            id: id.to_string(),
            parent_id: None,
            timestamp: "2024-01-01T00:00:00.000Z".to_string(),
            fields: value
                .as_object()
                .expect("object")
                .clone()
                .into_iter()
                .collect(),
        };
        let usage = |input: u64, output: u64| {
            json!({
                "input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": input + output,
                "cost": {"input": 0.1, "output": 0.2, "cacheRead": 0, "cacheWrite": 0, "total": 0.3},
            })
        };
        // The retained branch starts at the compaction boundary: the summarizer's usage row
        // carries no model of its own and no `model_change` row precedes it on the walk.
        let entries = vec![
            entry(
                &json!({"type": "branch_summary", "summary": "cut", "usage": usage(30, 3)}),
                "b1",
            ),
            entry(
                &json!({
                    "type": "message",
                    "message": {"role": "assistant", "content": "resumed", "provider": "openai", "model": "gpt-a", "usage": usage(100, 10)},
                }),
                "e1",
            ),
        ];
        let branch: Vec<&crate::session_store::SessionEntry> = entries.iter().collect();
        let (own, _) = compute_own_and_total_usage(&branch, &entries);
        let seeded = compute_own_usage_by_model(
            &branch,
            &entries,
            &own,
            Some(&("openai".to_string(), "gpt-a".to_string())),
        )
        .expect("the seed resolves the boundary rows");
        assert_eq!(seeded.len(), 1);
        assert_eq!(seeded[0]["provider"], json!("openai"));
        assert_eq!(seeded[0]["id"], json!("gpt-a"));
        assert_eq!(seeded[0]["ownUsage"]["totalTokens"], json!(143));
        // The unseeded walk keeps the foreign-file contract: rows resolving to no model omit
        // the breakdown.
        assert_eq!(
            compute_own_usage_by_model(&branch, &entries, &own, None),
            None
        );
    }
}
