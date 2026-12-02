//! The strict `models/catalog.v1.json` schema.
//! `schemaVersion` must be exactly `1`; an entry carrying a `headers`
//! key is invalid (request headers live in the compiled transport
//! templates).

use std::collections::BTreeSet;

use serde::Deserialize;

use pa_types::ai::{Model, ModelCompat, ModelCost, ModelInput, ThinkingLevelMap};
use pa_types::JsNumber;

use crate::compat::is_model_compat;

const MAX_MODEL_CATALOG_MODELS: usize = 20_000;
const MAX_SKIPPED_SAMPLE_IDS: usize = 5;
const MAX_SKIPPED_SAMPLE_ID_CHARS: usize = 128;

#[derive(Debug, Clone)]
pub struct ModelCatalogV1 {
    pub schema_version: u64,
    pub models: Vec<Model>,
    pub skipped_entries: usize,
}

/// How an invalid entry is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidEntries {
    /// Remote refresh: drop bad entries, keep the rest.
    SkipInvalid,
    /// Bundled/strict loads: one bad entry rejects the payload.
    Reject,
}

/// The strict catalog entry schema (TS `strictObject`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CatalogModelSchema {
    id: String,
    name: String,
    api: String,
    provider: String,
    #[serde(rename = "baseUrl")]
    base_url: String,
    reasoning: bool,
    #[serde(default)]
    thinking_level_map: Option<ThinkingLevelMap>,
    input: Vec<ModelInput>,
    cost: CatalogCost,
    #[serde(rename = "contextWindow")]
    context_window: u64,
    #[serde(rename = "maxTokens")]
    max_tokens: u64,
    #[serde(default)]
    featured: Option<bool>,
    #[serde(default)]
    compat: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogCost {
    input: JsNumber,
    output: JsNumber,
    cache_read: JsNumber,
    cache_write: JsNumber,
}

#[derive(Debug, Deserialize)]
struct CatalogEnvelope {
    models: Vec<serde_json::Value>,
}

/// Parse a catalog payload against the strict schema.
///
/// # Errors
///
/// Fails on an unsupported `schemaVersion`, an empty or oversized `models`
/// list, invalid entries, duplicates, or no surviving entry.
pub fn parse_model_catalog(
    value: &serde_json::Value,
    policy: InvalidEntries,
) -> Result<ModelCatalogV1, String> {
    let Some(object) = value.as_object() else {
        return Err("Unsupported model catalog schema version".into());
    };
    if object
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        return Err("Unsupported model catalog schema version".into());
    }
    let Some(models) = object.get("models").and_then(serde_json::Value::as_array) else {
        return Err("Invalid model catalog model count".into());
    };
    if models.is_empty() || models.len() > MAX_MODEL_CATALOG_MODELS {
        return Err("Invalid model catalog model count".into());
    }
    // The envelope accepts only the declared keys (schemaVersion literal +
    // the models array); unknown top-level keys are not rejected (TS parity).
    let envelope: CatalogEnvelope = serde_json::from_value(value.clone())
        .map_err(|_| "Invalid model catalog entry".to_string())?;
    let _ = envelope.models.len();

    let total = models.len();
    let mut parsed: Vec<Model> = Vec::with_capacity(total);
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut skipped_entries = 0usize;
    let mut skipped_sample_ids: Vec<String> = Vec::new();
    for candidate in models {
        let model = match parse_entry(candidate) {
            Ok(model) => model,
            Err(error) => match policy {
                InvalidEntries::SkipInvalid => {
                    skipped_entries += 1;
                    if skipped_sample_ids.len() < MAX_SKIPPED_SAMPLE_IDS {
                        if let Some(id) = candidate.get("id").and_then(serde_json::Value::as_str) {
                            if !id.is_empty() {
                                skipped_sample_ids
                                    .push(id.chars().take(MAX_SKIPPED_SAMPLE_ID_CHARS).collect());
                            }
                        }
                    }
                    tracing::debug!(error, "skipping invalid model catalog entry");
                    continue;
                }
                InvalidEntries::Reject => return Err(error),
            },
        };
        if !seen.insert((model.provider.clone(), model.id.clone())) {
            return Err(format!(
                "Duplicate model catalog entry [\"{}\",\"{}\"]",
                model.provider, model.id
            ));
        }
        parsed.push(model);
    }
    if skipped_entries > 0 {
        tracing::warn!(
            skipped = skipped_entries,
            kept = parsed.len(),
            total,
            sample_ids = ?skipped_sample_ids,
            "catalog parse skipped {skipped_entries} of {total} invalid entries"
        );
    }
    if parsed.is_empty() {
        return Err("Model catalog has no compatible entries".into());
    }
    Ok(ModelCatalogV1 {
        schema_version: 1,
        models: parsed,
        skipped_entries,
    })
}

fn parse_entry(candidate: &serde_json::Value) -> Result<Model, String> {
    let entry: CatalogModelSchema = serde_json::from_value(candidate.clone())
        .map_err(|_| "Invalid model catalog entry".to_string())?;
    validate_entry(&entry)?;
    if !is_model_compat(&entry.api, entry.compat.as_ref()) {
        return Err("Invalid model catalog entry".into());
    }
    Ok(Model {
        id: entry.id,
        name: entry.name,
        api: entry.api,
        provider: entry.provider,
        base_url: entry.base_url,
        reasoning: entry.reasoning,
        thinking_level_map: entry.thinking_level_map,
        input: entry.input,
        cost: ModelCost {
            input: entry.cost.input,
            output: entry.cost.output,
            cache_read: entry.cost.cache_read,
            cache_write: entry.cost.cache_write,
        },
        context_window: entry.context_window,
        max_tokens: entry.max_tokens,
        max_tokens_explicit: false,
        featured: entry.featured,
        serving: None,
        headers: None,
        compat: entry.compat.map(|raw| ModelCompat { raw }),
    })
}

fn validate_entry(entry: &CatalogModelSchema) -> Result<(), String> {
    no_control_chars_nonempty(&entry.id, 1_024)?;
    no_control_chars_nonempty(&entry.name, 1_024)?;
    bounded(&entry.api, 1, 128)?;
    bounded(&entry.provider, 1, 128)?;
    bounded(&entry.base_url, 0, 2_048)?;
    if entry.input.is_empty() || entry.input.len() > 2 {
        return Err("Invalid model catalog entry".into());
    }
    for cost in [
        entry.cost.input,
        entry.cost.output,
        entry.cost.cache_read,
        entry.cost.cache_write,
    ] {
        let value = cost.as_f64();
        if !value.is_finite() || !(0.0..=1_000_000.0).contains(&value) {
            return Err("Invalid model catalog entry".into());
        }
    }
    if !(1..=100_000_000).contains(&entry.context_window)
        || !(1..=100_000_000).contains(&entry.max_tokens)
    {
        return Err("Invalid model catalog entry".into());
    }
    if let Some(map) = &entry.thinking_level_map {
        for value in map.values().flatten() {
            bounded(value, 1, 128)?;
        }
    }
    Ok(())
}

fn bounded(value: &str, min: usize, max: usize) -> Result<(), String> {
    let length = value.chars().count();
    if length < min || length > max {
        return Err("Invalid model catalog entry".into());
    }
    Ok(())
}

fn no_control_chars_nonempty(value: &str, max: usize) -> Result<(), String> {
    bounded(value, 1, max)?;
    if value
        .chars()
        .any(|c| (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)))
    {
        return Err("Invalid model catalog entry".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(overrides: &serde_json::Value) -> serde_json::Value {
        let mut base = json!({
            "id": "model-a",
            "name": "Model A",
            "api": "openai-completions",
            "provider": "openai",
            "baseUrl": "https://api.openai.com/v1",
            "reasoning": false,
            "input": ["text"],
            "cost": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite": 1.25},
            "contextWindow": 128_000,
            "maxTokens": 4_096,
        });
        if let (Some(target), Some(source)) = (base.as_object_mut(), overrides.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        base
    }

    fn catalog(models: impl AsRef<[serde_json::Value]>) -> serde_json::Value {
        json!({"schemaVersion": 1, "models": models.as_ref()})
    }

    #[test]
    // Golden equality is the contract: cacheWrite must round-trip the fixture's exact 1.25.
    #[allow(clippy::float_cmp)]
    fn parses_a_valid_entry_with_its_thinking_levels() {
        let payload = catalog(vec![entry(&json!({
            "reasoning": true,
            "thinkingLevelMap": {"off": null, "low": "low", "high": "high", "xhigh": "max"}
        }))]);
        let parsed = parse_model_catalog(&payload, InvalidEntries::Reject).expect("valid");
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.models[0].id, "model-a");
        assert_eq!(parsed.models[0].cost.cache_write.as_f64(), 1.25);
        let map = parsed.models[0].thinking_level_map.as_ref().expect("map");
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn unsupported_version_rejects() {
        for version in [json!(2), json!(3), json!(0)] {
            let payload = json!({"schemaVersion": version, "models": [entry(&json!({}))]});
            assert!(parse_model_catalog(&payload, InvalidEntries::Reject).is_err());
        }
        assert!(parse_model_catalog(&json!({"models": []}), InvalidEntries::Reject).is_err());
    }

    #[test]
    fn headers_key_rejects_the_entry() {
        let payload = catalog(vec![
            entry(&json!({"id": "good"})),
            entry(&json!({"id": "evil", "headers": {"User-Agent": "x/1"}})),
        ]);
        assert!(parse_model_catalog(&payload, InvalidEntries::Reject).is_err());
        let parsed = parse_model_catalog(&payload, InvalidEntries::SkipInvalid).expect("kept rest");
        let ids: Vec<&str> = parsed.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["good"], "the headers-carrying entry drops");
    }

    #[test]
    fn range_violations_reject() {
        for bad in [
            json!({"contextWindow": 0}),
            json!({"maxTokens": 0}),
            json!({"contextWindow": 200_000_000}),
            json!({"cost": {"input": 2_000_000, "output": 2, "cacheRead": 0, "cacheWrite": 0}}),
            json!({"input": []}),
            json!({"input": ["text", "text", "image"]}),
            json!({"baseUrl": "x".repeat(3_000)}),
            json!({"id": ""}),
            json!({"name": "\u{7}bad"}),
            json!({"thinkingLevelMap": {"ultra": "max"}}),
            json!({"thinkingLevelMap": {"high": ""}}),
            json!({"api": ""}),
            json!({"surprise": 1}),
            json!({"api": "anthropic-messages", "compat": {"supportsStore": true}}),
        ] {
            let payload = catalog(vec![entry(&bad)]);
            assert!(
                parse_model_catalog(&payload, InvalidEntries::Reject).is_err(),
                "expected rejection"
            );
        }
    }

    #[test]
    fn duplicates_reject_even_in_skip_mode() {
        let payload = catalog(vec![entry(&json!({})), entry(&json!({}))]);
        let err = parse_model_catalog(&payload, InvalidEntries::SkipInvalid)
            .expect_err("duplicate rejected");
        assert!(err.contains("Duplicate"), "{err}");
    }

    #[test]
    fn skip_invalid_drops_bad_entries_and_keeps_the_rest() {
        let payload = catalog(vec![
            entry(&json!({"id": "bad", "contextWindow": 0})),
            entry(&json!({"id": "good-1"})),
            entry(&json!({"id": "bad-2", "input": []})),
            entry(&json!({"id": "good-2"})),
        ]);
        let parsed = parse_model_catalog(&payload, InvalidEntries::SkipInvalid).expect("kept rest");
        let ids: Vec<&str> = parsed.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["good-1", "good-2"]);
        let all_bad = catalog(vec![entry(&json!({"contextWindow": 0}))]);
        assert!(
            parse_model_catalog(&all_bad, InvalidEntries::SkipInvalid).is_err(),
            "empty after skipping"
        );
    }

    #[test]
    fn envelope_allows_unknown_top_level_keys() {
        let mut payload = catalog(vec![entry(&json!({}))]);
        payload
            .as_object_mut()
            .unwrap()
            .insert("generatedAt".into(), json!("2026-09-21"));
        assert!(parse_model_catalog(&payload, InvalidEntries::Reject).is_ok());
    }

    #[test]
    fn negative_cost_entries_are_rejected_and_skipped() {
        let negative_cases = [
            (
                "neg-openrouter",
                json!({"input": -1, "output": -1, "cacheRead": 0, "cacheWrite": 0}),
            ),
            (
                "neg-input",
                json!({"input": -0.01, "output": 2, "cacheRead": 0, "cacheWrite": 0}),
            ),
            (
                "neg-output",
                json!({"input": 1, "output": -0.5, "cacheRead": 0, "cacheWrite": 0}),
            ),
            (
                "neg-cache-read",
                json!({"input": 1, "output": 2, "cacheRead": -1, "cacheWrite": 0}),
            ),
            (
                "neg-cache-write",
                json!({"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": -0.25}),
            ),
        ];

        for (id, cost) in &negative_cases {
            let payload = catalog(vec![entry(&json!({"id": id, "cost": cost}))]);
            assert!(
                parse_model_catalog(&payload, InvalidEntries::Reject).is_err(),
                "expected reject for {id}"
            );
            assert!(
                parse_model_catalog(&payload, InvalidEntries::SkipInvalid).is_err(),
                "expected empty-after-skip for sole negative-cost entry {id}"
            );
        }

        let mut models: Vec<serde_json::Value> = negative_cases
            .iter()
            .map(|(id, cost)| entry(&json!({"id": id, "cost": cost})))
            .collect();
        models.push(entry(&json!({
            "id": "zero-cost-valid",
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        })));
        let parsed =
            parse_model_catalog(&catalog(models), InvalidEntries::SkipInvalid).expect("valid kept");
        let ids: Vec<&str> = parsed.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["zero-cost-valid"]);
        assert_eq!(parsed.skipped_entries, negative_cases.len());
    }

    #[derive(Default)]
    struct WarnRecord {
        message: String,
        skipped: Option<u64>,
        kept: Option<u64>,
        total: Option<u64>,
        sample_ids: Option<String>,
    }

    impl tracing::field::Visit for WarnRecord {
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            match field.name() {
                "skipped" => self.skipped = Some(value),
                "kept" => self.kept = Some(value),
                "total" => self.total = Some(value),
                _ => {}
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            match field.name() {
                "message" => self.message = format!("{value:?}"),
                "sample_ids" => self.sample_ids = Some(format!("{value:?}")),
                _ => {}
            }
        }
    }

    thread_local! {
        static THREAD_WARNS: std::cell::RefCell<Option<Vec<WarnRecord>>> =
            const { std::cell::RefCell::new(None) };
    }

    struct WarnCollector;

    impl tracing::Subscriber for WarnCollector {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                THREAD_WARNS.with(|slot| {
                    if let Some(events) = slot.borrow_mut().as_mut() {
                        let mut record = WarnRecord::default();
                        event.record(&mut record);
                        events.push(record);
                    }
                });
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    fn capture_thread_warns<R>(f: impl FnOnce() -> R) -> (R, Vec<WarnRecord>) {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                THREAD_WARNS.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        }
        INSTALL.call_once(|| {
            let _ = tracing::subscriber::set_global_default(WarnCollector);
        });
        THREAD_WARNS.with(|slot| {
            *slot.borrow_mut() = Some(Vec::new());
        });
        let _guard = ResetGuard;
        let result = f();
        let events = THREAD_WARNS.with(|slot| slot.borrow_mut().take().unwrap_or_default());
        (result, events)
    }

    #[test]
    fn skip_invalid_emits_warn_summary_with_counts_and_sample_ids() {
        let clean = catalog(vec![entry(&json!({"id": "clean-1"}))]);
        let (parsed, captured) =
            capture_thread_warns(|| parse_model_catalog(&clean, InvalidEntries::SkipInvalid));
        let parsed = parsed.expect("clean");
        assert_eq!(parsed.skipped_entries, 0);
        assert!(captured.is_empty(), "clean catalog emits no warning");

        let mixed = catalog(vec![
            entry(&json!({"id": "good-1"})),
            entry(
                &json!({"id": "bad-neg", "cost": {"input": -1, "output": -1, "cacheRead": 0, "cacheWrite": 0}}),
            ),
            json!({"id": "bad-missing-reasoning", "name": "x", "api": "openai-completions", "provider": "openai", "baseUrl": "https://api.openai.com/v1", "input": ["text"], "cost": {"input": 1, "output": 2, "cacheRead": 0}, "contextWindow": 128_000, "maxTokens": 4_096}),
            entry(&json!({"id": "bad-ctx", "contextWindow": 0})),
            entry(&json!({"id": "bad-input", "input": []})),
            entry(&json!({"id": "bad-api", "api": ""})),
            entry(&json!({"id": "bad-sixth", "maxTokens": 0})),
            entry(&json!({"id": "good-2"})),
        ]);
        let (parsed, captured) =
            capture_thread_warns(|| parse_model_catalog(&mixed, InvalidEntries::SkipInvalid));
        let parsed = parsed.expect("mixed");
        assert_eq!(parsed.models.len(), 2);
        assert_eq!(parsed.skipped_entries, 6);
        assert_eq!(captured.len(), 1, "one aggregate warn summary");
        let record = &captured[0];
        assert_eq!(record.skipped, Some(6));
        assert_eq!(record.kept, Some(2));
        assert_eq!(record.total, Some(8));
        assert!(
            record.message.contains("skipped 6 of 8 invalid entries"),
            "{}",
            record.message
        );
        let samples = record.sample_ids.as_deref().unwrap_or_default();
        for id in [
            "bad-neg",
            "bad-missing-reasoning",
            "bad-ctx",
            "bad-input",
            "bad-api",
        ] {
            assert!(samples.contains(id), "missing sample id {id} in {samples}");
        }
        assert!(
            !samples.contains("bad-sixth"),
            "sample_ids capped at {MAX_SKIPPED_SAMPLE_IDS}: {samples}"
        );

        let all_bad = catalog(vec![
            entry(&json!({"id": "bad-a", "contextWindow": 0})),
            entry(
                &json!({"id": "bad-b", "cost": {"input": -1, "output": 0, "cacheRead": 0, "cacheWrite": 0}}),
            ),
        ]);
        let (result, captured) =
            capture_thread_warns(|| parse_model_catalog(&all_bad, InvalidEntries::SkipInvalid));
        assert!(result.is_err());
        assert_eq!(
            captured.len(),
            1,
            "all-invalid parse still emits warn summary"
        );
        assert_eq!(captured[0].skipped, Some(2));
        assert_eq!(captured[0].kept, Some(0));
        assert_eq!(captured[0].total, Some(2));
    }
}
