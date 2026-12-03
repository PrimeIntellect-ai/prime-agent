//! The factory host bridge battery: the declared-selector extraction, the
//! `run` preflight (catalog resolution, the allowlist pin, request auth, the
//! session-model fallback), and the request validation (#3184 battery
//! style).

use std::path::Path;

use serde_json::{json, Map};

use crate::refinement::{empty_harness_state, save_harness_state, HarnessEntry, RefinementKind};

use super::{FactoryActivityRequest, FactoryHost, FactoryHostConfig};

const MODELS_JSON: &str = r#"{
  "providers": {
    "testprov": {
      "baseUrl": "http://localhost:9",
      "apiKey": "bridge-key",
      "api": "openai-completions",
      "models": [
        { "id": "declared-model", "name": "Declared Model", "contextWindow": 128000 },
        { "id": "shared-id", "name": "Shared One", "contextWindow": 128000 },
        { "id": "other-model", "name": "Other Model", "contextWindow": 128000 }
      ]
    },
    "otherprov": {
      "baseUrl": "http://localhost:10",
      "apiKey": "other-key",
      "api": "openai-completions",
      "models": [
        { "id": "shared-id", "name": "Shared Two", "contextWindow": 128000 }
      ]
    },
  }
}"#;

fn write_catalog(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("models.json"), MODELS_JSON).unwrap();
}

fn session_model() -> pa_agent::types::Model {
    serde_json::from_value(json!({
        "id": "session-model", "name": "Session Model", "api": "openai-completions",
        "provider": "testprov", "base_url": "http://localhost:9", "reasoning": false,
        "cost": { "input": 1.5, "output": 2.5, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 128_000, "maxTokens": 4096
    }))
    .unwrap()
}

fn harness_entry(id: &str, kind: RefinementKind, arguments: &serde_json::Value) -> HarnessEntry {
    let reference = Map::new();
    let mut metadata = Map::new();
    if kind == RefinementKind::Subagent {
        metadata.insert("model".to_string(), json!("testprov/declared-model"));
    }
    HarnessEntry {
        id: id.to_string(),
        kind,
        title: id.to_string(),
        content: "content".to_string(),
        path: String::new(),
        scope: None,
        reference,
        arguments: arguments.as_object().cloned().unwrap_or_default(),
        metadata,
        source: "test".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        version: 1,
    }
}

/// Write one harness state file: global entries in `agent_dir/harness`, an
/// optional local overlay in `<dir>/local`.
fn write_harness_state(
    agent_dir: &Path,
    global_entries: &[HarnessEntry],
    local_entries: &[HarnessEntry],
) {
    let global_dir = crate::refinement::get_global_harness_state_dir(agent_dir);
    let mut global = empty_harness_state();
    global.schema = 1;
    for entry in global_entries {
        global
            .entries
            .get_mut(&entry.kind)
            .unwrap()
            .insert(entry.id.clone(), entry.clone());
    }
    save_harness_state(&global_dir, &global).unwrap();
    if !local_entries.is_empty() {
        let local_dir = agent_dir.join("local-harness");
        let mut local = empty_harness_state();
        local.schema = 1;
        for entry in local_entries {
            local
                .entries
                .get_mut(&entry.kind)
                .unwrap()
                .insert(entry.id.clone(), entry.clone());
        }
        save_harness_state(&local_dir, &local).unwrap();
    }
}

fn factory_entry(spec_id: &str, spec: &serde_json::Value) -> HarnessEntry {
    harness_entry(spec_id, RefinementKind::Factory, spec)
}

/// One factory entry's on-disk shape: the spec rides under `machine` (the
/// dag sugar under `dag`), exactly like `create_factory` stores it.
fn machine_entry(spec_id: &str, spec: &serde_json::Value) -> HarnessEntry {
    factory_entry(spec_id, &json!({ "machine": spec }))
}

fn dag_entry(spec_id: &str, spec: &serde_json::Value) -> HarnessEntry {
    factory_entry(spec_id, &json!({ "dag": spec }))
}

fn inline_machine(model: &str) -> serde_json::Value {
    json!({
        "run": { "max_parallel": 2 },
        "states": [
            { "id": "research", "entry": true,
              "subagent": { "prompt": "Do the work.", "model": model } }
        ]
    })
}

fn host(
    dir: &Path,
    session_model: Option<pa_agent::types::Model>,
    allowed_models: Option<Vec<String>>,
    local: bool,
) -> FactoryHost {
    FactoryHost::new(FactoryHostConfig {
        agent_dir: dir.to_path_buf(),
        global_harness_dir: crate::refinement::get_global_harness_state_dir(dir),
        local_harness_dir: local.then(|| dir.join("local-harness")),
        session_model,
        allowed_models,
    })
}

/// The declared selectors: an inline subagent object's `model`, and a
/// referenced harness subagent entry's `metadata.model`, from both spec
/// forms, deduped.

#[test]
fn declared_model_selectors_cover_both_subagent_forms_and_spec_forms() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            harness_entry("researcher", RefinementKind::Subagent, &json!({})),
            machine_entry(
                "inline",
                &json!({
                    "states": [
                        { "id": "a", "entry": true,
                          "subagent": { "prompt": "p", "model": "testprov/declared-model" } },
                        { "id": "b", "subagent": { "prompt": "p" } }
                    ]
                }),
            ),
            machine_entry(
                "byref",
                &json!({
                    "states": [{ "id": "a", "entry": true, "subagent": "researcher" }]
                }),
            ),
            dag_entry(
                "dag",
                &json!({
                    "nodes": [
                        { "id": "a", "subagent": "researcher" },
                        { "id": "b", "subagent": { "prompt": "p", "model": "otherprov/shared-id" } }
                    ]
                }),
            ),
        ],
        &[],
    );
    let bridge = host(dir.path(), None, None, false);
    assert_eq!(
        bridge.spec_model_selectors("inline").unwrap(),
        vec!["testprov/declared-model".to_string()]
    );
    assert_eq!(
        bridge.spec_model_selectors("byref").unwrap(),
        vec!["testprov/declared-model".to_string()]
    );
    assert_eq!(
        bridge.spec_model_selectors("dag").unwrap(),
        vec![
            "testprov/declared-model".to_string(),
            "otherprov/shared-id".to_string()
        ]
    );
    // An unknown spec reads as None: the preflight passes through (the
    // kernel's own `run()` reports unknown specs).
    assert!(bridge.spec_model_selectors("missing").is_none());
}

/// A stored `"machine": null` beside a `dag` is the dag form — the
/// null-is-absent read every settled seam makes — so the preflight must
/// fall through to the dag's declared models, never read the null as an
/// empty machine (which exempted the dag's inline model selections from
/// the allowlist and auth checks before any child spawned).
#[test]
fn a_null_machine_falls_through_to_the_dag_spec() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            // The poisoned shape only the /refine writer can store: the
            // kernel's Python `create_factory` writes exactly one of the
            // two keys; the planner's null-is-absent validation accepts
            // the dag form with an explicit null machine.
            factory_entry(
                "swept",
                &json!({
                    "dag": {
                        "nodes": [
                            { "id": "a",
                              "subagent": { "prompt": "p", "model": "testprov/declared-model" } }
                        ]
                    },
                    "machine": serde_json::Value::Null,
                }),
            ),
            // The bare null-dag mirror: the machine form wins, the null
            // dag must not shadow it.
            factory_entry(
                "machined",
                &json!({
                    "machine": {
                        "states": [
                            { "id": "a", "entry": true,
                              "subagent": { "prompt": "p", "model": "testprov/declared-model" } }
                        ]
                    },
                    "dag": serde_json::Value::Null,
                }),
            ),
        ],
        &[],
    );
    let bridge = host(dir.path(), None, None, false);
    assert_eq!(
        bridge.spec_model_selectors("swept").unwrap(),
        vec!["testprov/declared-model".to_string()],
        "the null machine falls through to the dag's declared models"
    );
    assert_eq!(
        bridge.spec_model_selectors("machined").unwrap(),
        vec!["testprov/declared-model".to_string()],
        "the null dag never shadows the machine form"
    );
    // End to end: the allowlist blocks the dag's declared model, so the
    // preflight must refuse the run (before the fix the read answered no
    // declared models and the preflight passed).
    let gated = host(
        dir.path(),
        None,
        Some(vec!["otherprov/allowed".to_string()]),
        false,
    );
    let refused = gated.preflight_run("swept");
    assert!(
        refused.is_err(),
        "the allowlist gate sees the dag form's declared model: {refused:?}"
    );
}

/// One subagent entry with an explicit title and model (the shared
/// helper hard-codes both to the id).
fn titled_subagent(id: &str, title: &str, model: &str) -> HarnessEntry {
    let mut metadata = Map::new();
    metadata.insert("model".to_string(), json!(model));
    HarnessEntry {
        id: id.to_string(),
        kind: RefinementKind::Subagent,
        title: title.to_string(),
        content: "Do the work.".to_string(),
        path: String::new(),
        scope: None,
        reference: Map::new(),
        arguments: Map::new(),
        metadata,
        source: "test".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        version: 1,
    }
}

/// The kernel's own resolution order, tier by tier — the id, then the
/// title, within a tier before the next tier — so a local TITLED
/// subagent wins over a global ID of the same name: the old id-first
/// sweep matched the global id while the kernel's harness `get` +
/// title scan spawns the local titled subagent, so the preflight
/// validated (and allowlisted) the wrong model.
#[test]
fn a_local_title_wins_over_a_global_id_of_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        // Global: the id "researcher", a model the allowlist would
        // happily allow while the kernel spawns another.
        &[
            titled_subagent("researcher", "g-titled", "testprov/other-model"),
            machine_entry(
                "spec",
                &json!({
                    "states": [{ "id": "a", "entry": true, "subagent": "researcher" }]
                }),
            ),
        ],
        // Local: the TITLE "researcher" under a different id, the model
        // the kernel's tier order actually spawns — and the SAME spec
        // entry the run names, because the kernel's unprefixed spec
        // lookup reads one store (its harness `get` has no
        // local-then-global fall-through): a spec stored only globally
        // is an UNKNOWN SPEC to the kernel, so the run the end-to-end
        // allowlist pins judge would reject before any spawn — the
        // bypass scenario must run a spec the kernel actually accepts.
        &[
            titled_subagent("titled-researcher", "researcher", "testprov/declared-model"),
            machine_entry(
                "spec",
                &json!({
                    "states": [{ "id": "a", "entry": true, "subagent": "researcher" }]
                }),
            ),
        ],
    );
    let bridge = host(dir.path(), None, None, true);
    assert_eq!(
        bridge.spec_model_selectors("spec").unwrap(),
        vec!["testprov/declared-model".to_string()],
        "the local titled subagent's model is the one the preflight reads"
    );
    // End to end, the allowlist pins the model the kernel actually
    // spawns (the local-title model): a gate that allows only the
    // global-id model must REFUSE the run — the exact bypass the old
    // id-first sweep produced, letting a blocked model spawn — and a
    // gate that allows the local-title model passes it.
    let allows_only_global_id = host(
        dir.path(),
        None,
        Some(vec!["testprov/other-model".to_string()]),
        true,
    );
    assert!(
        allows_only_global_id.preflight_run("spec").is_err(),
        "the allowlist gate must judge the model the run actually spawns"
    );
    let allows_actual = host(
        dir.path(),
        None,
        Some(vec!["testprov/declared-model".to_string()]),
        true,
    );
    assert!(
        allows_actual.preflight_run("spec").is_ok(),
        "the allowed actual model passes the gate"
    );
}

/// Among duplicate titles within a tier, the kernel's title scan reads
/// `harness.list` — sorted by (kind, path, title, id) — so it picks the
/// (path, id)-least entry; the preflight must read the same one, not
/// whichever entry the harness map's iteration order happens to offer.
#[test]
fn a_duplicate_title_resolves_the_kernel_list_order() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    let spec = json!({
        "states": [{ "id": "a", "entry": true, "subagent": "researcher" }]
    });
    write_harness_state(
        dir.path(),
        &[
            machine_entry("spec", &spec),
            // Two same-title locals; the kernel's sorted title scan picks
            // the (path, id)-least: path "", id "aaa-worker".
            titled_subagent("zzz-worker", "researcher", "testprov/other-model"),
        ],
        &[
            titled_subagent("aaa-worker", "researcher", "testprov/declared-model"),
            titled_subagent("mmm-worker", "researcher", "testprov/shared-id"),
        ],
    );
    let bridge = host(dir.path(), None, None, true);
    assert_eq!(
        bridge.spec_model_selectors("spec").unwrap(),
        vec!["testprov/declared-model".to_string()],
        "the (path, id)-least same-title entry is the one the preflight reads"
    );
}

/// The local overlay shadows the global spec by id (the merge's `local:`
/// rule keeps the shadowed global reachable under its own id).
#[test]
fn local_state_shadows_the_global_spec() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            harness_entry("researcher", RefinementKind::Subagent, &json!({})),
            machine_entry("spec", &inline_machine("testprov/other-model")),
        ],
        &[machine_entry(
            "spec",
            &inline_machine("missingprov/model-x"),
        )],
    );
    // The bridge without the local dir sees the global spec.
    let global_only = host(dir.path(), None, None, false);
    global_only.preflight_run("spec").unwrap();
    // With the local dir, the shadowed spec's unresolvable model fails
    // the preflight loudly.
    let with_local = host(dir.path(), None, None, true);
    let error = with_local.preflight_run("spec").unwrap_err().to_string();
    assert!(
        error.starts_with("Requested factory model \"missingprov/model-x\" is unavailable"),
        "{error}"
    );
}

/// An unresolvable subagent reference skips only its own state's read
/// (the kernel's `run()` owns the unknown-reference error): every other
/// state's declared models still preflight — one unknown reference must
/// not exempt a spec's declared models from the catalog, allowlist, and
/// auth checks (the mutation check on the best-effort read: the whole-spec
/// `None` read would pass both specs through untouched).
#[test]
fn an_unknown_reference_skips_only_its_own_state() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            harness_entry("researcher", RefinementKind::Subagent, &json!({})),
            machine_entry(
                "mixed",
                &json!({
                    "states": [
                        { "id": "ghosted", "entry": true, "subagent": "ghost" },
                        { "id": "declared",
                          "subagent": { "prompt": "p", "model": "missingprov/model-x" } }
                    ]
                }),
            ),
            machine_entry(
                "allghost",
                &json!({ "states": [{ "id": "a", "entry": true, "subagent": "ghost" }] }),
            ),
        ],
        &[],
    );
    let bridge = host(dir.path(), None, None, false);
    // The sibling state's declared model still preflights loudly.
    assert_eq!(
        bridge.spec_model_selectors("mixed").unwrap(),
        vec!["missingprov/model-x".to_string()]
    );
    let error = bridge.preflight_run("mixed").unwrap_err().to_string();
    assert!(
        error.starts_with("Requested factory model \"missingprov/model-x\" is unavailable"),
        "{error}"
    );
    // A spec whose only reference is unknown stays best-effort clean: the
    // kernel's own `run()` owns the unknown-reference error.
    assert_eq!(
        bridge.spec_model_selectors("allghost").unwrap(),
        Vec::<String>::new()
    );
    bridge.preflight_run("allghost").unwrap();
}

/// Scoped ids (`local:`/`global:`) resolve their own store, exactly like
/// the kernel harness's `_strip_scope_prefix`: a scoped run preflights
/// against the exact entry it will execute (the mutation check: raw-map
/// lookups miss scoped ids entirely, so a scoped run would skip the
/// whole preflight).
#[test]
fn scoped_ids_preflight_their_own_store() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            harness_entry("researcher", RefinementKind::Subagent, &json!({})),
            machine_entry("global-scoped", &inline_machine("missingprov/model-x")),
            machine_entry(
                "byref-scoped",
                &json!({
                    "states": [
                        { "id": "a", "entry": true, "subagent": "global:researcher" }
                    ]
                }),
            ),
        ],
        &[machine_entry(
            "local-scoped",
            &inline_machine("testprov/other-model"),
        )],
    );
    let bridge = host(dir.path(), None, None, true);
    // The global-scoped id preflights the GLOBAL spec's declared model.
    let error = bridge
        .preflight_run("global:global-scoped")
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("Requested factory model \"missingprov/model-x\" is unavailable"),
        "{error}"
    );
    // The local-scoped id resolves the LOCAL store's spec.
    assert_eq!(
        bridge.spec_model_selectors("local:local-scoped").unwrap(),
        vec!["testprov/other-model".to_string()]
    );
    bridge.preflight_run("local:local-scoped").unwrap();
    // A scoped subagent reference resolves its own store's entry.
    assert_eq!(
        bridge.spec_model_selectors("byref-scoped").unwrap(),
        vec!["testprov/declared-model".to_string()],
        "the global: reference resolves the global researcher entry"
    );
}

/// The `run` preflight: a declared model resolves through the catalog
/// (exact form and the TS short form) and passes with request auth.
#[test]
fn preflight_resolves_exact_and_short_form_selectors() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            machine_entry("exact", &inline_machine("testprov/declared-model")),
            machine_entry("short", &inline_machine("declared-model")),
            machine_entry("ambiguous", &inline_machine("shared-id")),
        ],
        &[],
    );
    let bridge = host(dir.path(), None, None, false);
    bridge.preflight_run("exact").unwrap();
    bridge.preflight_run("short").unwrap();
    // A bare id naming two models stays unresolved.
    let error = bridge.preflight_run("ambiguous").unwrap_err().to_string();
    assert!(
        error.starts_with("Requested factory model \"shared-id\" is unavailable"),
        "{error}"
    );
}

/// The allowlist pin refuses a resolved declared model outside the pin,
/// exactly like the #3184 router handler.
#[test]
fn the_allowlist_pin_refuses_a_resolved_declared_model() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[machine_entry(
            "spec",
            &inline_machine("testprov/declared-model"),
        )],
        &[],
    );
    let bridge = host(dir.path(), None, Some(vec!["other/*".to_string()]), false);
    let error = bridge.preflight_run("spec").unwrap_err().to_string();
    assert_eq!(
        error,
        "Requested factory model \"testprov/declared-model\" is blocked by the model allowlist"
    );
    // A selector inside the pin resolves.
    let bridge = host(
        dir.path(),
        None,
        Some(vec!["testprov/*".to_string()]),
        false,
    );
    bridge.preflight_run("spec").unwrap();
}

/// The session-model fallback: a declared selector naming the session's own
/// model (which the catalog does not carry) passes unless its provider is
/// stale or expired — the #3184 gate.
#[test]
fn the_session_model_fallback_gates_on_the_stale_provider() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[
            machine_entry("named", &inline_machine("testprov/session-model")),
            machine_entry("foreign", &inline_machine("testprov/other-model")),
        ],
        &[],
    );
    let bridge = host(dir.path(), Some(session_model()), None, false);
    bridge.preflight_run("named").unwrap();
    // A declared selector the catalog carries never reaches the fallback.
    bridge.preflight_run("foreign").unwrap();
    // Without a session model, the catalog-miss selector fails loudly.
    let bridge = host(dir.path(), None, None, false);
    let error = bridge.preflight_run("named").unwrap_err().to_string();
    assert!(
        error.starts_with("Requested factory model \"testprov/session-model\" is unavailable"),
        "{error}"
    );
}

/// A spec whose states declare no models passes: every state rides the
/// spawn path's default chain, resolved per spawn.
#[test]
fn a_spec_without_declared_models_preflights_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path());
    write_harness_state(
        dir.path(),
        &[machine_entry(
            "spec",
            &json!({"states": [{ "id": "a", "entry": true, "subagent": { "prompt": "p" } }]}),
        )],
        &[],
    );
    let bridge = host(dir.path(), None, None, false);
    bridge.preflight_run("spec").unwrap();
    // An unknown spec passes through: the kernel's `run()` owns the
    // unknown-spec error.
    bridge.preflight_run("missing").unwrap();
}

/// The request validation: known actions, required targets per action, and
/// the bounded watch timeout.
#[test]
fn factory_activity_requests_validate_like_the_kernel_frame() {
    let parse =
        |action: &str, run_id: Option<&str>, spec_id: Option<&str>, timeout_ms: Option<u64>| {
            FactoryActivityRequest::parse(action, run_id, spec_id, timeout_ms, None, None)
        };
    // the happy shapes
    assert_eq!(
        parse("graph", None, None, None).unwrap(),
        FactoryActivityRequest {
            action: "graph",
            run_id: None,
            spec_id: None,
            timeout_ms: None,
            selector: None,
        }
    );
    assert_eq!(
        parse("graph", Some("  "), None, None).unwrap().run_id,
        None,
        "whitespace-only targets read as absent"
    );
    assert_eq!(
        parse("watch", Some("run-1"), None, Some(2_000))
            .unwrap()
            .timeout_ms,
        Some(2_000)
    );
    assert_eq!(
        parse("run", None, Some("spec-1"), None)
            .unwrap()
            .spec_id
            .as_deref(),
        Some("spec-1")
    );
    assert_eq!(
        parse("peek", None, None, None).unwrap(),
        FactoryActivityRequest {
            action: "peek",
            run_id: None,
            spec_id: None,
            timeout_ms: None,
            selector: None,
        }
    );
    // the library action's target-free pair: the list takes no target,
    // and the graph read names the machine through `specId` (never a
    // `runId`, which the library never reads).
    assert_eq!(
        parse("library", None, None, None).unwrap(),
        FactoryActivityRequest {
            action: "library",
            run_id: None,
            spec_id: None,
            timeout_ms: None,
            selector: None,
        }
    );
    assert_eq!(
        parse("library", None, Some("pr-manager"), None)
            .unwrap()
            .spec_id
            .as_deref(),
        Some("pr-manager")
    );
    // the node view's read names the run and its state (`specId`).
    assert_eq!(
        parse("node", Some("run-1"), Some("review"), None).unwrap(),
        FactoryActivityRequest {
            action: "node",
            run_id: Some("run-1".to_string()),
            spec_id: Some("review".to_string()),
            timeout_ms: None,
            selector: None,
        }
    );
    assert_eq!(
        parse("node", None, Some("review"), None)
            .unwrap_err()
            .to_string(),
        "factory activity node requires runId"
    );
    assert_eq!(
        parse("node", Some("run-1"), None, None)
            .unwrap_err()
            .to_string(),
        "factory activity node requires specId"
    );
    // the node selector: both values or neither, each a non-negative
    // integer; a malformed value never narrows to "the latest instance".
    let node = |entry: Option<serde_json::Value>, instance: Option<serde_json::Value>| {
        FactoryActivityRequest::parse(
            "node",
            Some("run-1"),
            Some("review"),
            None,
            entry.as_ref(),
            instance.as_ref(),
        )
    };
    assert_eq!(
        node(Some(json!(0)), Some(json!(2))).unwrap().selector,
        Some((0, 2))
    );
    assert_eq!(node(None, None).unwrap().selector, None);
    for (entry, instance, error) in [
        (
            Some(json!(null)),
            Some(json!(null)),
            "factory activity node entry must be a non-negative integer",
        ),
        (
            Some(json!("0")),
            Some(json!(0)),
            "factory activity node entry must be a non-negative integer",
        ),
        (
            Some(json!(0)),
            Some(json!(-1)),
            "factory activity node instance must be a non-negative integer",
        ),
        (
            Some(json!(0)),
            None,
            "factory activity node entry and instance selectors must be provided together",
        ),
        (
            None,
            Some(json!(0)),
            "factory activity node entry and instance selectors must be provided together",
        ),
    ] {
        assert_eq!(node(entry, instance).unwrap_err().to_string(), error);
    }
    // unknown action
    assert_eq!(
        parse("bogus", None, None, None).unwrap_err().to_string(),
        "unknown factory activity action"
    );
    // required targets
    assert_eq!(
        parse("status", None, None, None).unwrap_err().to_string(),
        "factory activity status requires runId"
    );
    assert_eq!(
        parse("watch", None, None, None).unwrap_err().to_string(),
        "factory activity watch requires runId"
    );
    assert_eq!(
        parse("stop", None, None, None).unwrap_err().to_string(),
        "factory activity stop requires runId"
    );
    assert_eq!(
        parse("resume", None, None, None).unwrap_err().to_string(),
        "factory activity resume requires runId"
    );
    assert_eq!(
        parse("run", None, None, None).unwrap_err().to_string(),
        "factory activity run requires specId"
    );
    // peek takes no target: a targeted peek has no live claim behind it.
    assert_eq!(
        parse("peek", Some("run-1"), None, None)
            .unwrap_err()
            .to_string(),
        "factory activity peek takes no runId or specId"
    );
    assert_eq!(
        parse("peek", None, Some("spec-1"), None)
            .unwrap_err()
            .to_string(),
        "factory activity peek takes no runId or specId"
    );
    // the watch bound
    assert!(parse("watch", Some("r"), None, Some(60_000)).is_ok());
    let error = parse("watch", Some("r"), None, Some(60_001))
        .unwrap_err()
        .to_string();
    assert_eq!(error, "factory activity timeoutMs must be at most 60000");
}

/// `factory.compile` loads a machine directory with the shared Rust loader
/// and answers the canonical spec, or every load problem in one error.
#[tokio::test]
async fn factory_compile_answers_the_spec_or_every_problem() {
    let dir = tempfile::tempdir().unwrap();
    let machine_dir = dir.path().join("hello");
    std::fs::create_dir_all(machine_dir.join("prompts")).unwrap();
    std::fs::write(
        machine_dir.join("machine.toml"),
        "format = 1\nname = \"hello\"\nversion = 1\ndescription = \"Say hello\"\n\n[params]\nwho = { type = \"text\" }\n\n[states.greet]\nentry = true\nagent = { prompt = \"prompts/greet.md\" }\noutputs = { line = \"text\" }\n",
    )
    .unwrap();
    std::fs::write(machine_dir.join("prompts/greet.md"), "Greet {{who}}.\n").unwrap();
    let mut handlers = crate::kernel::shared::HostRequestHandlers::default();
    super::register_factory_compile_host_handler(&mut handlers, dir.path());
    let handler = handlers
        .get(super::FACTORY_COMPILE_REQUEST_TYPE)
        .unwrap()
        .clone();
    let call =
        |data: serde_json::Value| handler(crate::kernel::shared::HostRequestPayload { data });

    let reply =
        call(json!({"path": machine_dir.display().to_string(), "params": {"who": "World"}}))
            .await
            .unwrap();
    assert_eq!(
        reply,
        json!({
            "name": "hello", "version": 1, "description": "Say hello", "author": null,
            "spec": {
                "run": {},
                "params": {"who": "World"},
                "states": [{
                    "id": "greet", "entry": true,
                    "subagent": {"prompt": "Greet {who}.\n\n## Outputs\n\nBefore you finish, hand back your outputs from your Python REPL:\n\n    await rlm.factory.emit(line=...)\n\n- `line`: text\n\nThe call checks every value and raises with the exact field when one is wrong; fix it and call again. Each call sets the outputs it names, and a later call replaces them. A file output takes a path, and the file is copied when you emit it."},
                    "outputs": [{"name": "line", "type": "text"}],
                    "emit": {"outputs": [{"name": "line", "type": "text"}], "records": {}},
                }],
                "transitions": [],
            },
            "path": machine_dir.display().to_string(),
        })
    );
    let error = call(json!({"path": machine_dir.display().to_string()}))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "{}: machine.toml: params.who: required: pass it when the live machine starts (who=text)",
            machine_dir.display()
        )
    );

    // Direct MACHINE.md file paths compile through pa_factory::read_machine_md.
    let md_path = dir.path().join("notes/MACHINE.md");
    std::fs::create_dir_all(md_path.parent().unwrap()).unwrap();
    std::fs::write(
        &md_path,
        "---\nname: notes\ndescription: Take notes.\nversion: 1\nauthor: Tester\n---\n\n```machine-spec\n{\"states\": [{\"id\": \"a\", \"entry\": true, \"subagent\": {\"prompt\": \"Write notes.\", \"model\": \"provider/v2\"}}], \"transitions\": []}\n```\n",
    )
    .unwrap();
    let md_reply = call(json!({"path": md_path.display().to_string(), "params": {}}))
        .await
        .unwrap();
    assert_eq!(md_reply["name"], "notes");
    assert_eq!(md_reply["path"], md_path.display().to_string());
    assert_eq!(
        md_reply["spec"]["states"][0]["subagent"]["model"],
        "provider/v2"
    );
}

/// `factory.describe` resolves a library machine by name for the machines
/// page's drill-in: a machine directory answers its template spec (param
/// placeholders kept), its params and each state's files; a `MACHINE.md`
/// answers its spec and one inline file per state.
#[tokio::test]
async fn factory_describe_answers_a_library_machine_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let machines = dir.path().join("machines");
    let machine_dir = machines.join("hello-describe");
    std::fs::create_dir_all(machine_dir.join("prompts")).unwrap();
    std::fs::write(
        machine_dir.join("machine.toml"),
        "format = 1\nname = \"hello-describe\"\nversion = 1\ndescription = \"Say hello\"\n\n[params]\nwho = { type = \"text\" }\n\n[states.greet]\nentry = true\nagent = { prompt = \"prompts/greet.md\" }\n",
    )
    .unwrap();
    std::fs::write(machine_dir.join("prompts/greet.md"), "Greet {{who}}.\n").unwrap();
    std::fs::create_dir_all(machines.join("notes-describe")).unwrap();
    std::fs::write(
        machines.join("notes-describe/MACHINE.md"),
        "---\nname: notes-describe\ndescription: Take notes.\nversion: 1\nauthor: Tester\n---\n\n```machine-spec\n{\"states\": [{\"id\": \"a\", \"entry\": true, \"subagent\": {\"prompt\": \"Write notes.\"}}], \"transitions\": []}\n```\n",
    )
    .unwrap();
    let mut handlers = crate::kernel::shared::HostRequestHandlers::default();
    super::register_factory_compile_host_handler(&mut handlers, dir.path());
    let describe = handlers
        .get(super::FACTORY_DESCRIBE_REQUEST_TYPE)
        .unwrap()
        .clone();
    let call = |name: &str| {
        describe(crate::kernel::shared::HostRequestPayload {
            data: json!({ "name": name }),
        })
    };

    let described = call("hello-describe").await.unwrap();
    assert_eq!(
        described["params"],
        json!([{"name": "who", "type": "text"}])
    );
    assert_eq!(
        (&described["files"], &described["state_files"]),
        (
            &json!([{"path": "prompts/greet.md", "text": "Greet {{who}}.\n"}]),
            &json!([{"state": "greet", "paths": ["prompts/greet.md"]}])
        )
    );
    assert_eq!(
        described["spec"]["states"][0]["subagent"]["prompt"]
            .as_str()
            .unwrap()
            .lines()
            .next(),
        Some("Greet {who}.")
    );
    assert!(described["spec"].get("params").is_none());

    let described = call("notes-describe").await.unwrap();
    assert_eq!(described["spec"]["states"][0]["id"], json!("a"));
    assert_eq!(
        (&described["files"], &described["state_files"]),
        (
            &json!([{"path": "MACHINE.md \u{b7} a", "text": "Write notes."}]),
            &json!([{"state": "a", "paths": ["MACHINE.md \u{b7} a"]}])
        )
    );

    assert!(call("no-such-machine-describe").await.is_err());
}

/// A temp session dir, a cwd holding `DESIGN.md`, and the emit and check
/// handlers registered for a contract with a file port and a record port.
struct EmitFixture {
    _dir: tempfile::TempDir,
    session_dir: std::path::PathBuf,
    cwd: std::path::PathBuf,
    contract: serde_json::Value,
    handlers: crate::kernel::shared::HostRequestHandlers,
}

impl EmitFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("session");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("DESIGN.md"), "# Design\n").unwrap();
        let contract = json!({
            "outputs": [
                {"name": "design", "type": "file"},
                {"name": "verdict", "type": "verdict"},
            ],
            "records": {"verdict": [["decision", "enum(approve, rework)"]]},
            "inputs": {"task": "fix it", "plan": {"steps": 2}},
        });
        let mut handlers = crate::kernel::shared::HostRequestHandlers::default();
        super::register_factory_emit_host_handlers(
            contract.clone(),
            session_dir.clone(),
            cwd.clone(),
            &mut handlers,
        );
        super::register_factory_check_host_handler(&mut handlers);
        Self {
            _dir: dir,
            session_dir,
            cwd,
            contract,
            handlers,
        }
    }

    async fn request(
        &self,
        request_type: &str,
        data: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let handler = self.handlers.get(request_type).unwrap().clone();
        handler(crate::kernel::shared::HostRequestPayload { data }).await
    }

    fn outputs_file(&self) -> std::path::PathBuf {
        self.session_dir.join(super::FACTORY_OUTPUTS_FILE)
    }

    fn written(&self) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(self.outputs_file()).unwrap()).unwrap()
    }
}

/// A valid emit is accepted: the file port is copied beside the session,
/// each call merges into the outputs file, and the reply names the
/// required ports still owed.
#[tokio::test]
async fn a_valid_emit_merges_into_the_outputs_file_and_copies_file_ports() {
    let fixture = EmitFixture::new();
    assert_eq!(
        fixture
            .request("factory.emit", json!({"outputs": {"design": "DESIGN.md"}}))
            .await
            .unwrap(),
        json!({"accepted": ["design"], "missing": ["verdict"]})
    );
    let copy = std::path::PathBuf::from(fixture.written()["design"].as_str().unwrap());
    assert!(copy.starts_with(fixture.session_dir.join("factory-files/design")));
    assert_eq!(copy.file_name().unwrap(), "DESIGN.md");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "# Design\n");
    assert_eq!(
        fixture
            .request(
                "factory.emit",
                json!({"outputs": {"verdict": {"decision": "approve"}}})
            )
            .await
            .unwrap(),
        json!({"accepted": ["verdict"], "missing": []})
    );
    assert_eq!(
        fixture.written(),
        json!({"design": copy.display().to_string(), "verdict": {"decision": "approve"}})
    );
}

/// A wrong-typed value fails with its exact field path, in `factory.emit`
/// and in the `factory.check` a python state's outputs pass through.
#[tokio::test]
async fn a_wrong_typed_emit_names_the_exact_field() {
    let fixture = EmitFixture::new();
    let wrong = json!({"verdict": {"decision": "ship"}});
    let expected = "verdict.decision: \"ship\" is not one of approve, rework";
    let error = fixture
        .request("factory.emit", json!({"outputs": wrong}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
    let error = fixture
        .request(
            "factory.check",
            json!({"contract": fixture.contract, "outputs": wrong}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
}

/// A python state's outputs go through `factory.check`, which refuses a
/// `file` port: only an agent child's `factory.emit` copies a file.
#[tokio::test]
async fn a_python_output_check_refuses_a_file_port() {
    let fixture = EmitFixture::new();
    let error = fixture
        .request(
            "factory.check",
            json!({"contract": fixture.contract, "outputs": {"design": "DESIGN.md"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "design: a python state cannot return a file output; a file port needs an agent state's `rlm.factory.emit`, which copies it beside the session"
    );
}

/// One bad port refuses the whole emit: the valid port in the same call
/// is not kept, no file is copied, and the ports accepted before stay
/// exactly as they were.
#[tokio::test]
async fn a_refused_emit_writes_nothing() {
    let fixture = EmitFixture::new();
    fixture
        .request(
            "factory.emit",
            json!({"outputs": {"verdict": {"decision": "rework"}}}),
        )
        .await
        .unwrap();
    let before = std::fs::read(fixture.outputs_file()).unwrap();
    let error = fixture
        .request(
            "factory.emit",
            json!({"outputs": {"verdict": {"decision": "approve"}, "design": "MISSING.md"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "design: cannot read {}: No such file or directory (os error 2)",
            fixture.cwd.join("MISSING.md").display()
        )
    );
    assert_eq!(std::fs::read(fixture.outputs_file()).unwrap(), before);
    assert!(!fixture.session_dir.join(super::FACTORY_FILES_DIR).exists());
}

/// A relative file port resolves against the directory the kernel was in
/// at the emit, not the session's cwd from when the engine was built.
#[tokio::test]
async fn a_relative_file_port_resolves_against_the_emit_cwd() {
    let fixture = EmitFixture::new();
    let moved = fixture.cwd.join("moved");
    std::fs::create_dir_all(&moved).unwrap();
    std::fs::write(moved.join("PLAN.md"), "# Plan\n").unwrap();
    fixture
        .request(
            "factory.emit",
            json!({"outputs": {"design": "PLAN.md"}, "cwd": moved.display().to_string()}),
        )
        .await
        .unwrap();
    let copy = fixture.written()["design"].as_str().unwrap().to_string();
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "# Plan\n");
}

/// `factory.inputs` answers the values bound into the child's contract.
#[tokio::test]
async fn factory_inputs_answers_the_bound_inputs() {
    let fixture = EmitFixture::new();
    assert_eq!(
        fixture.request("factory.inputs", json!({})).await.unwrap(),
        json!({"inputs": {"task": "fix it", "plan": {"steps": 2}}})
    );
}

/// Two emits at the same time both merge: the read-merge-write is one
/// critical section per session dir, so neither call loses the ports of
/// the other. A corrupt outputs file refuses instead of silently resetting
/// every port that was accepted before.
#[test]
fn concurrent_emits_merge_and_a_corrupt_file_refuses() {
    let fixture = EmitFixture::new();
    let emits: Vec<_> = [
        json!({"design": "DESIGN.md"}),
        json!({"verdict": {"decision": "approve"}}),
    ]
    .into_iter()
    .map(|outputs| {
        let (contract, session_dir, cwd) = (
            fixture.contract.clone(),
            fixture.session_dir.clone(),
            fixture.cwd.clone(),
        );
        std::thread::spawn(move || {
            super::emit_outputs(&contract, &session_dir, &cwd, &json!({"outputs": outputs}))
        })
    })
    .collect();
    for emit in emits {
        emit.join().unwrap().unwrap();
    }
    let mut ports: Vec<String> = fixture
        .written()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    ports.sort();
    assert_eq!(ports, ["design", "verdict"]);

    // A corrupt outputs file refuses: the earlier ports were NOT reset.
    std::fs::write(fixture.outputs_file(), b"{ not json").unwrap();
    let error = super::emit_outputs(
        &fixture.contract,
        &fixture.session_dir,
        &fixture.cwd,
        &json!({"outputs": {"verdict": {"decision": "approve"}}}),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("factory-outputs.json is not readable"),
        "the corrupt file must refuse loudly: {error}"
    );
    assert_eq!(
        std::fs::read(fixture.outputs_file()).unwrap(),
        b"{ not json"
    );
}

/// The bytes the committed outputs file references for `port`.
fn committed_bytes(session_dir: &Path, port: &str) -> String {
    let outputs: serde_json::Value = serde_json::from_slice(
        &std::fs::read(session_dir.join(super::FACTORY_OUTPUTS_FILE)).unwrap(),
    )
    .unwrap();
    std::fs::read_to_string(outputs[port].as_str().unwrap()).unwrap()
}

/// An emit that fails after copying one file port leaves the committed
/// outputs file and the bytes it references exactly as they were, and
/// removes the copy it staged.
#[test]
fn an_emit_that_fails_after_staging_keeps_the_committed_outputs_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let (session_dir, cwd) = (dir.path().join("session"), dir.path().join("work"));
    std::fs::create_dir_all(&cwd).unwrap();
    let contract = json!({"outputs": [
        {"name": "design", "type": "file"},
        {"name": "notes", "type": "file"},
    ]});
    let emit = |outputs: serde_json::Value| {
        super::emit_outputs(&contract, &session_dir, &cwd, &json!({"outputs": outputs}))
    };
    std::fs::write(cwd.join("DESIGN.md"), "first").unwrap();
    std::fs::write(cwd.join("NOTES.md"), "notes").unwrap();
    emit(json!({"design": "DESIGN.md"})).unwrap();
    let before = std::fs::read(session_dir.join(super::FACTORY_OUTPUTS_FILE)).unwrap();
    // `design` stages fine; `notes` cannot create its directory.
    let files_dir = session_dir.join(super::FACTORY_FILES_DIR);
    std::fs::write(files_dir.join("notes"), "in the way").unwrap();
    std::fs::write(cwd.join("DESIGN.md"), "second").unwrap();
    emit(json!({"design": "DESIGN.md", "notes": "NOTES.md"})).unwrap_err();
    assert_eq!(
        std::fs::read(session_dir.join(super::FACTORY_OUTPUTS_FILE)).unwrap(),
        before
    );
    assert_eq!(committed_bytes(&session_dir, "design"), "first");
    assert_eq!(
        std::fs::read_dir(files_dir.join("design")).unwrap().count(),
        1
    );
}

/// Two emits of the same file port at the same time, from files with the
/// same name: the committed outputs pair each call's value with that
/// call's own bytes, and only the winner's copy is kept.
#[test]
fn concurrent_emits_of_one_file_port_commit_one_calls_bytes() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("session");
        let contract = json!({
            "outputs": [
                {"name": "design", "type": "file"},
                {"name": "verdict", "type": "verdict"},
            ],
            "records": {"verdict": [["decision", "enum(approve, rework)"]]},
        });
        let emits: Vec<_> = ["approve", "rework"]
            .into_iter()
            .map(|decision| {
                let cwd = dir.path().join(decision);
                std::fs::create_dir_all(&cwd).unwrap();
                std::fs::write(cwd.join("DESIGN.md"), decision).unwrap();
                let (contract, session_dir) = (contract.clone(), session_dir.clone());
                std::thread::spawn(move || {
                    let outputs = json!({"design": "DESIGN.md", "verdict": {"decision": decision}});
                    super::emit_outputs(&contract, &session_dir, &cwd, &json!({"outputs": outputs}))
                })
            })
            .collect();
        for emit in emits {
            emit.join().unwrap().unwrap();
        }
        let outputs: serde_json::Value = serde_json::from_slice(
            &std::fs::read(session_dir.join(super::FACTORY_OUTPUTS_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            committed_bytes(&session_dir, "design"),
            outputs["verdict"]["decision"].as_str().unwrap()
        );
        let copies = session_dir.join(super::FACTORY_FILES_DIR).join("design");
        assert_eq!(std::fs::read_dir(copies).unwrap().count(), 1);
    }
}

/// A name resolves through the one library scan: a directory compiles, a
/// MACHINE.md answers its spec and refuses params, a broken or missing name
/// says so.
#[test]
fn factory_compile_resolves_names_through_the_library_scan() {
    let repo = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let dir = repo.path().join("hello");
    std::fs::create_dir_all(dir.join("prompts")).unwrap();
    std::fs::write(
        dir.join("machine.toml"),
        "format = 1\nname = \"hello\"\nversion = 1\ndescription = \"Say hello\"\n\n[states.greet]\nentry = true\nagent = { prompt = \"prompts/greet.md\" }\n",
    )
    .unwrap();
    std::fs::write(dir.join("prompts/greet.md"), "Greet.\n").unwrap();
    std::fs::create_dir_all(user.path().join("sweep")).unwrap();
    let md = user.path().join("sweep/MACHINE.md");
    std::fs::write(
        &md,
        "---\nname: sweep\ndescription: Sweep.\n---\n```machine-spec\n{\"states\": [{\"id\": \"a\", \"entry\": true, \"subagent\": {\"prompt\": \"Go.\"}}]}\n```\n",
    )
    .unwrap();
    let levels = [
        pa_factory::Level {
            source: "repo".to_string(),
            dir: repo.path().to_path_buf(),
        },
        pa_factory::Level {
            source: "user".to_string(),
            dir: user.path().to_path_buf(),
        },
    ];
    let compiled = super::compile_machine(&json!({"name": "hello"}), &levels).unwrap();
    assert_eq!(compiled["path"], dir.display().to_string());
    assert_eq!(compiled["spec"]["states"][0]["id"], "greet");
    let file = super::compile_machine(&json!({"name": "sweep"}), &levels).unwrap();
    assert_eq!(file["path"], md.display().to_string());
    assert_eq!(file["spec"]["states"][0]["subagent"]["prompt"], "Go.");
    assert!(
        super::compile_machine(&json!({"name": "sweep", "params": {"x": 1}}), &levels)
            .unwrap_err()
            .to_string()
            .starts_with("params apply to machine directories")
    );
    assert_eq!(
        super::compile_machine(&json!({"name": "absent"}), &levels)
            .unwrap_err()
            .to_string(),
        "no library machine named \"absent\" (machines: hello, sweep)"
    );
}

/// `factory.validate` answers the spec's errors (structure, then limits),
/// then the name's and description's, and the `max_transitions` bound.
#[tokio::test]
async fn factory_validate_checks_a_spec_and_its_export_fields() {
    let mut handlers = crate::kernel::shared::HostRequestHandlers::default();
    super::register_factory_compile_host_handler(&mut handlers, Path::new("/nonexistent"));
    let handler = handlers
        .get(super::FACTORY_VALIDATE_REQUEST_TYPE)
        .unwrap()
        .clone();
    let call =
        |data: serde_json::Value| handler(crate::kernel::shared::HostRequestPayload { data });
    let valid = json!({"states": [{"id": "a", "entry": true, "subagent": "w"}]});
    assert_eq!(
        call(json!({"spec": valid})).await.unwrap(),
        json!({"errors": [], "max_transitions": 10_000})
    );
    let reply = call(json!({
        "spec": {"run": {"max_parallel": 65}, "states": [{"id": "a", "subagent": "w", "retries": 11}]},
        "name": "Bad Name",
        "description": "two\nlines",
    }))
    .await
    .unwrap();
    assert_eq!(
        reply["errors"],
        json!([
            "state a retries must be an integer between 0 and 10",
            "factory machine requires at least one entry state",
            "run max_parallel must be an integer between 1 and 64",
            "machine name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)",
            "frontmatter description must be a single line",
        ])
    );
}
