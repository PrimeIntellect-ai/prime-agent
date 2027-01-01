use super::*;
use serde_json::{json, Value};

fn wire_entry(id: &str, input: f64, output: f64) -> serde_json::Value {
    json!({
        "id": id,
        "display_name": id,
        "pricing": {"input_usd_per_mtok": input, "output_usd_per_mtok": output},
        "specs": {
            "context_window": 200_000,
            "max_output_tokens": 32_768,
            "supports_reasoning": true,
            "modalities": {"input": ["text", "image"], "output": ["text"]},
        },
    })
}

fn payload(ids: &[&str]) -> serde_json::Value {
    json!({"data": ids.iter().map(|id| wire_entry(id, 1.0, 2.0)).collect::<Vec<_>>()})
}

#[test]
fn private_ids_are_recognized() {
    assert!(is_private_prime_inference_model_id("internal/foo"));
    assert!(is_private_prime_inference_model_id("DEV/bar"));
    assert!(is_private_prime_inference_model_id("x:y"));
    assert!(!is_private_prime_inference_model_id(
        "anthropic/claude-fable-5"
    ));
}

#[test]
fn scope_keys_isolate_credentials() {
    let test_key = |offset: u8| {
        let mut key = String::with_capacity(5);
        for b in [b'k', b'e', b'y', b'-', b'a' + offset] {
            key.push(char::from(b));
        }
        key
    };
    let key_a = test_key(0);
    let key_b = test_key(1);
    let a = scope_key(&key_a, "team-1");
    let b = scope_key(&key_b, "team-1");
    let c = scope_key(&key_a, "team-2");
    assert_ne!(a, b);
    assert_ne!(a, c);
    // HMAC-SHA256(key-a, prefix || team-1), computed independently with Python's hmac module.
    assert_eq!(
        a,
        "7e096109859d5e296cb2b307b0b272639499dca9d98f8ca8417e0a506b072ad6"
    );
}

#[test]
fn parse_drops_bad_entries_and_rejects_duplicates() {
    let value = json!({"data": [
        wire_entry("good", 1.0, 2.0),
        {"id": "no-pricing"},
        {"id": "good", "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 1.0}},
    ]});
    let err = parse_prime_inference_model_catalog(&value, false).expect_err("duplicate");
    assert!(err.contains("Duplicate"), "{err}");
    let value = json!({"data": [
        wire_entry("good", 1.0, 2.0),
        {"id": "no-pricing"},
        {"id": "", "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 1.0}},
    ]});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("kept rest");
    assert_eq!(entries.len(), 1);
    // Routes without tool support drop; a null specs object parses as
    // absent (the build falls back to the compiled template); an
    // undeclared parameter list stays.
    let mut with_tools = wire_entry("z-ai/glm-5.3", 1.0, 2.0);
    with_tools["supported_parameters"] =
        json!(["max_tokens", "temperature", "tools", "tool_choice"]);
    let mut without_tools = wire_entry("meta-llama/Llama-3.2-1B-Instruct", 1.0, 2.0);
    without_tools["supported_parameters"] = json!(["max_tokens", "temperature", "top_p"]);
    let mut null_specs = wire_entry("openai/gpt-5.6", 1.0, 2.0);
    null_specs["specs"] = Value::Null;
    let undeclared = wire_entry("qwen/qwen3.8-max", 1.0, 4.0);
    let value = json!({"data": [with_tools, without_tools, null_specs, undeclared]});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["z-ai/glm-5.3", "openai/gpt-5.6", "qwen/qwen3.8-max"]
    );
    let null_specs_entry = &entries[1];
    assert!(null_specs_entry.context_window.is_none());
    assert!(null_specs_entry.reasoning.is_none());
    assert!(parse_prime_inference_model_catalog(&json!({"data": []}), false).is_err());
    assert!(parse_prime_inference_model_catalog(&json!({"data": []}), true).is_ok());
    assert!(parse_prime_inference_model_catalog(&json!({}), false).is_err());
}

#[test]
fn serving_class_parses_and_carries_into_the_built_model() {
    let mut hosted = wire_entry("z-ai/glm-5.3", 1.0, 2.0);
    hosted["serving"] = json!("hosted");
    let mut gateway = wire_entry("anthropic/claude-fable-5", 1.0, 2.0);
    gateway["serving"] = json!("gateway");
    let mut unknown = wire_entry("qwen/qwen3.8-max", 1.0, 4.0);
    unknown["serving"] = json!("quantum");
    let unlabeled = wire_entry("openai/gpt-5.6", 1.0, 2.0);
    let value = json!({"data": [hosted, gateway, unknown, unlabeled]});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    let built =
        build_prime_inference_models(&[], &entries, false, Some(0), &CrossSpecIndex::default())
            .expect("built");
    let serving: Vec<Option<ModelServing>> = built.iter().map(|model| model.serving).collect();
    assert_eq!(
        serving,
        [
            Some(ModelServing::Hosted),
            Some(ModelServing::Gateway),
            None,
            None
        ]
    );
}

#[test]
fn build_gates_on_coverage() {
    let compiled = transports::prime_inference_offline_entries();
    let ids: Vec<&str> = compiled.iter().map(|m| m.id.as_str()).take(60).collect();
    let entries = parse_prime_inference_model_catalog(&payload(&ids), false).expect("entries");
    let built =
        build_prime_inference_models(&compiled, &entries, false, None, &CrossSpecIndex::default())
            .expect("coverage met (60 >= 55)");
    assert_eq!(built.len(), 60);
    assert!(built.iter().all(|m| m.provider == "prime-inference"));

    // A smaller valid account catalog builds without needing to match half
    // the compiled table; explicit `minimum_models` still gates callers
    // that require a specific floor.
    let thin: Vec<&str> = compiled.iter().map(|m| m.id.as_str()).take(5).collect();
    let entries = parse_prime_inference_model_catalog(&payload(&thin), false).expect("entries");
    let built =
        build_prime_inference_models(&compiled, &entries, false, None, &CrossSpecIndex::default())
            .expect("a 5-row valid account catalog builds");
    assert_eq!(built.len(), 5);
    assert!(
        build_prime_inference_models(
            &compiled,
            &entries,
            false,
            Some(6),
            &CrossSpecIndex::default()
        )
        .is_none(),
        "an explicit minimum_models floor is still enforced"
    );

    // Under never-drop-served, a valid public gateway row with no compiled
    // template builds with conservative defaults even under `None`.
    let unknown = json!({"data": [{
        "id": "gateway/unknown-model",
        "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 1.0},
    }]});
    let entries = parse_prime_inference_model_catalog(&unknown, false).expect("entries");
    let built =
        build_prime_inference_models(&compiled, &entries, false, None, &CrossSpecIndex::default())
            .expect("a valid served gateway row builds without a compiled template");
    assert_eq!(built.len(), 1);
    assert_eq!(built[0].context_window, FALLBACK_CONTEXT_WINDOW);

    // An empty build result is rejected under `None` so refresh retains
    // the last-good snapshot.
    assert!(
        build_prime_inference_models(&compiled, &[], false, None, &CrossSpecIndex::default())
            .is_none(),
        "empty build result is rejected when minimum_models is None"
    );

    let unknown = json!({"data": [{
        "id": "brand/new-model",
        "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 1.0},
    }]});
    let entries = parse_prime_inference_model_catalog(&unknown, false).expect("entries");
    let built = build_prime_inference_models(
        &compiled,
        &entries,
        false,
        Some(0),
        &CrossSpecIndex::default(),
    )
    .expect("built");
    assert_eq!(
        built.len(),
        1,
        "a served row builds with conservative defaults"
    );
    assert_eq!(built[0].context_window, FALLBACK_CONTEXT_WINDOW);
}

#[test]
fn valid_smaller_account_views_build_without_bundled_floor() {
    let compiled = transports::prime_inference_offline_entries();
    assert!(
        compiled.len() >= 100,
        "bundled table is large enough to expose the old ceil(bundled*0.5) floor"
    );

    // 5-row valid account view.
    let five: Vec<&str> = compiled.iter().map(|m| m.id.as_str()).take(5).collect();
    let entries = parse_prime_inference_model_catalog(&payload(&five), false).expect("entries");
    let built =
        build_prime_inference_models(&compiled, &entries, true, None, &CrossSpecIndex::default())
            .expect("5-row valid account view must build");
    assert_eq!(built.len(), 5);

    // 50-row valid account view (20 bundled + 30 new/null-spec models,
    // including google/gemini-4-neon and anthropic/claude-opus-5.5).
    let mut fifty_data: Vec<Value> = compiled
        .iter()
        .take(20)
        .map(|m| wire_entry(&m.id, 1.0, 2.0))
        .collect();
    fifty_data.push(json!({
        "id": "google/gemini-4-neon",
        "display_name": "Gemini 4 Neon",
        "pricing": {"input_usd_per_mtok": 1.25, "output_usd_per_mtok": 10.0},
        "specs": null,
    }));
    fifty_data.push(json!({
        "id": "anthropic/claude-opus-5.5",
        "display_name": "Claude Opus 5.5",
        "pricing": {"input_usd_per_mtok": 5.0, "output_usd_per_mtok": 25.0},
    }));
    for i in 0..28 {
        fifty_data.push(json!({
            "id": format!("newvendor/null-spec-model-{i}"),
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
            "specs": null,
        }));
    }
    assert_eq!(fifty_data.len(), 50);
    let fifty_entries = parse_prime_inference_model_catalog(&json!({"data": fifty_data}), false)
        .expect("50-row payload parses");
    let built_fifty = build_prime_inference_models(
        &compiled,
        &fifty_entries,
        true,
        None,
        &CrossSpecIndex::default(),
    )
    .expect("50-row valid account view must not be rejected against bundled table");
    assert_eq!(built_fifty.len(), 50);
    assert!(built_fifty.iter().any(|m| m.id == "google/gemini-4-neon"));
    assert!(built_fifty
        .iter()
        .any(|m| m.id == "anthropic/claude-opus-5.5"));
}

#[test]
fn zero_overlap_served_roster_builds_and_private_only_rejects_under_none() {
    let compiled = transports::prime_inference_offline_entries();

    // 60 zero-overlap valid served rows (never-drop-served accepts them).
    let zero_overlap_data: Vec<Value> = (0..60)
        .map(|i| {
            json!({
                "id": format!("nextgen/zero-overlap-model-{i}"),
                "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
                "specs": null,
            })
        })
        .collect();
    let zero_overlap_entries =
        parse_prime_inference_model_catalog(&json!({"data": zero_overlap_data}), false)
            .expect("60 zero-overlap rows parse");
    let built_zero_overlap = build_prime_inference_models(
        &compiled,
        &zero_overlap_entries,
        true,
        None,
        &CrossSpecIndex::default(),
    )
    .expect("60 valid zero-overlap served rows build");
    assert_eq!(built_zero_overlap.len(), 60);

    // Private-only response (zero public models) is rejected under
    // minimum_models = None for both include_private modes so a private-only
    // response can never wipe public routes.
    let private_only = json!({"data": [wire_entry("internal/team-only", 1.0, 2.0)]});
    let private_entries =
        parse_prime_inference_model_catalog(&private_only, false).expect("parses");
    for include_private in [false, true] {
        assert!(
            build_prime_inference_models(
                &compiled,
                &private_entries,
                include_private,
                None,
                &CrossSpecIndex::default()
            )
            .is_none(),
            "private-only response (include_private={include_private}) must be rejected under None"
        );
    }
    assert_eq!(
        build_prime_inference_models(
            &compiled,
            &private_entries,
            true,
            Some(0),
            &CrossSpecIndex::default()
        )
        .expect("explicit Some(0) still allows private-only")
        .len(),
        1
    );
}

#[test]
fn null_specs_rows_fall_back_to_templates_and_pass_the_gate() {
    let compiled = transports::prime_inference_offline_entries();
    // A live-shaped catalog: hosted rows (half with null specs) plus
    // gateway rows the compiled table never shipped (null specs).
    let mut data = Vec::new();
    for (index, model) in compiled.iter().take(60).enumerate() {
        let mut entry = json!({
            "id": model.id,
            "display_name": model.name,
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
        });
        entry["specs"] = if index % 2 == 0 {
            json!({
                "context_window": 200_000,
                "max_output_tokens": 32_768,
                "supports_reasoning": true,
                "modalities": {"input": ["text"], "output": ["text"]},
            })
        } else {
            Value::Null
        };
        data.push(entry);
    }
    data.push(json!({
        "id": "gateway/null-specs-only",
        "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
        "specs": null,
    }));
    let value = json!({"data": data});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    // The null-specs rows parse (the old parser dropped them wholesale,
    // which starved the coverage gate and rejected the whole catalog).
    assert_eq!(entries.len(), 61);
    let built =
        build_prime_inference_models(&compiled, &entries, false, None, &CrossSpecIndex::default())
            .expect("the gate passes (60 covered of 60 comparable)");
    assert_eq!(built.len(), 61);
    // The gateway-only row builds with conservative defaults.
    let gateway = built
        .iter()
        .find(|m| m.id == "gateway/null-specs-only")
        .expect("the gateway row builds with conservative defaults");
    assert_eq!(gateway.context_window, FALLBACK_CONTEXT_WINDOW);
    assert!(!gateway.input.contains(&ModelInput::Image));
    // A null-specs hosted row builds from its compiled template's shape.
    let fallback = built
        .iter()
        .find(|m| m.id == compiled[1].id)
        .expect("the null-specs hosted row built");
    assert_eq!(fallback.context_window, compiled[1].context_window);
    assert_eq!(fallback.max_tokens, compiled[1].max_tokens);
    assert_eq!(
        fallback.input.contains(&ModelInput::Image),
        compiled[1].input.contains(&ModelInput::Image)
    );
}

#[test]
fn null_specs_rows_without_a_template_adopt_provider_catalog_specs() {
    // A gateway row with null specs, no compiled template, and a
    // provider catalog entry for the same model id adopts the
    // provider's real specs, not the conservative defaults.
    let value = json!({"data": [
        {"id": "openai/test-cross-model", "display_name": "Test Cross Model",
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
        {"id": "openrouter/full-id-model", "display_name": "Full Id Model",
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
        {"id": "vendor/no-match-anywhere", "display_name": "No Match Anywhere",
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
    ]});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    // The provider catalog models the rows resolve against: one under
    // (provider, id) split matching, one whose own id already carries
    // the provider prefix (full-id matching).
    let mut split_match = template_model("test-cross-model");
    split_match.provider = "openai".into();
    split_match.context_window = 500_000;
    split_match.max_tokens = 64_000;
    let mut full_id_match = template_model("openrouter/full-id-model");
    full_id_match.provider = "openrouter".into();
    full_id_match.context_window = 400_000;
    full_id_match.max_tokens = 50_000;
    let cross = CrossSpecIndex::from_provider_models(vec![split_match, full_id_match]);
    let built = build_prime_inference_models(&[], &entries, false, Some(0), &cross).expect("built");

    let split = built
        .iter()
        .find(|m| m.id == "openai/test-cross-model")
        .expect("the split-matched row builds");
    assert_eq!(split.context_window, 500_000);
    assert_eq!(split.max_tokens, 64_000);
    assert!(split.reasoning, "the provider's reasoning flag is adopted");
    // The PI row keeps its own provider, api, base URL, and pricing.
    assert_eq!(split.provider, "prime-inference");
    assert_eq!(split.api, "openai-completions");
    assert_eq!(split.base_url, PRIME_INFERENCE_BASE_URL);
    assert!((split.cost.input.as_f64() - 1.0).abs() < 1e-9);

    let full_id = built
        .iter()
        .find(|m| m.id == "openrouter/full-id-model")
        .expect("the full-id-matched row builds");
    assert_eq!(full_id.context_window, 400_000);
    assert_eq!(full_id.max_tokens, 50_000);

    // A row with no match anywhere still gets the conservative
    // defaults.
    let unmatched = built
        .iter()
        .find(|m| m.id == "vendor/no-match-anywhere")
        .expect("the unmatched row still builds");
    assert_eq!(unmatched.context_window, FALLBACK_CONTEXT_WINDOW);
    assert_eq!(unmatched.max_tokens, FALLBACK_MAX_TOKENS);
    assert!(!unmatched.reasoning);
    assert_eq!(unmatched.thinking_level_map, None);
}

#[test]
fn gateway_rows_adopt_native_cross_spec_names_but_not_aggregator_names() {
    let catalog_model = |provider: &str, id: &str, name: &str| {
        let mut m = template_model(id);
        m.provider = provider.into();
        m.name = name.into();
        m
    };
    let mut aggregator = catalog_model("openrouter", "z-ai/glm-5.9", "Z.ai: GLM 5.9");
    aggregator.context_window = 500_000;
    aggregator.max_tokens = 64_000;
    aggregator.input = vec![ModelInput::Text, ModelInput::Image];
    aggregator.reasoning = true;
    let cross = CrossSpecIndex::from_provider_models(vec![
        catalog_model("openai", "gpt-6.2-astra", "GPT-6.2 Astra"),
        catalog_model("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
        catalog_model("openai", "gpt-6.2-full", "GPT-6.2 Full"),
        catalog_model("openai", "gpt-6.2-explicit", "Catalog Name"),
        catalog_model("openai", "gpt-6.2-blank", "   "),
        aggregator,
    ]);
    let value = json!({"data": [
        {"id": "openai/gpt-6.2-astra", "display_name": null,
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
        {"id": "anthropic/claude-sonnet-5.5", "display_name": null,
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
        {"id": "openai/gpt-6.2-full", "display_name": null,
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
         "specs": {"context_window": 200_000, "max_output_tokens": 32_000,
                   "supports_reasoning": true, "modalities": {"input": ["text"], "output": ["text"]}}},
        {"id": "openai/gpt-6.2-explicit", "display_name": "Endpoint Display Name",
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
        {"id": "openai/gpt-6.2-blank", "display_name": null,
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
        {"id": "z-ai/glm-5.9", "display_name": null,
         "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}, "specs": null},
    ]});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    let built = build_prime_inference_models(&[], &entries, false, Some(0), &cross).expect("built");
    let names: Vec<(&str, &str)> = built
        .iter()
        .map(|m| (m.id.as_str(), m.name.as_str()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("openai/gpt-6.2-astra", "GPT-6.2 Astra"),
            ("anthropic/claude-sonnet-5.5", "Claude Sonnet 5.5"),
            ("openai/gpt-6.2-full", "GPT-6.2 Full"),
            ("openai/gpt-6.2-explicit", "Endpoint Display Name"),
            ("openai/gpt-6.2-blank", "openai/gpt-6.2-blank"),
            ("z-ai/glm-5.9", "z-ai/glm-5.9"),
        ]
    );
    let agg_row = built
        .iter()
        .find(|m| m.id == "z-ai/glm-5.9")
        .expect("aggregator-matched row builds");
    assert_eq!(agg_row.context_window, 500_000);
    assert_eq!(agg_row.max_tokens, 64_000);
    assert_eq!(agg_row.input, vec![ModelInput::Text, ModelInput::Image]);
    assert!(agg_row.reasoning);
}

#[test]
fn cross_index_prefers_native_provider_id_over_aggregator_full_id() {
    let mut aggregator = template_model("openai/gpt-6.2-astra");
    aggregator.provider = "openrouter".into();
    aggregator.context_window = 128_000;
    aggregator.max_tokens = 16_384;
    aggregator.reasoning = false;

    let mut native = template_model("gpt-6.2-astra");
    native.provider = "openai".into();
    native.context_window = 1_050_000;
    native.max_tokens = 128_000;

    let mut full_id_only = template_model("vendor/only-full-id");
    full_id_only.provider = "openrouter".into();
    full_id_only.context_window = 256_000;
    full_id_only.max_tokens = 32_768;

    let expected_native = CrossSpecs {
        name: native.name.clone(),
        context_window: native.context_window,
        max_tokens: native.max_tokens,
        input: native.input.clone(),
        reasoning: native.reasoning,
    };
    let expected_full_id = CrossSpecs {
        name: full_id_only.name.clone(),
        context_window: full_id_only.context_window,
        max_tokens: full_id_only.max_tokens,
        input: full_id_only.input.clone(),
        reasoning: full_id_only.reasoning,
    };

    // Add the aggregator before the native entry so iteration order alone
    // cannot pick the native specs.
    let index = CrossSpecIndex::from_provider_models(vec![aggregator, native, full_id_only]);

    assert_eq!(
        index.resolve("openai/gpt-6.2-astra"),
        Some(ResolvedCrossSpecs {
            specs: &expected_native,
            adopt_name: true,
        })
    );
    assert_eq!(
        index.resolve("vendor/only-full-id"),
        Some(ResolvedCrossSpecs {
            specs: &expected_full_id,
            adopt_name: false,
        })
    );
}

#[test]
fn cross_index_matches_dot_version_to_dash_native_with_exact_precedence() {
    let mut native_dashed = template_model("claude-sonnet-5-5");
    native_dashed.provider = "anthropic".into();
    native_dashed.context_window = 1_000_000;
    native_dashed.max_tokens = 128_000;
    native_dashed.reasoning = true;
    native_dashed.input = vec![ModelInput::Text, ModelInput::Image];

    let mut dashed_for_provider_exact = template_model("claude-fable-5-2");
    dashed_for_provider_exact.provider = "anthropic".into();
    dashed_for_provider_exact.context_window = 200_000;
    dashed_for_provider_exact.max_tokens = 32_000;

    let mut exact_provider_id = template_model("claude-fable-5.2");
    exact_provider_id.provider = "anthropic".into();
    exact_provider_id.context_window = 500_000;
    exact_provider_id.max_tokens = 64_000;

    let mut native_dashed_over_aggregator = template_model("claude-opus-5-1");
    native_dashed_over_aggregator.provider = "anthropic".into();
    native_dashed_over_aggregator.context_window = 200_000;
    native_dashed_over_aggregator.max_tokens = 32_000;

    let mut aggregator_full_id = template_model("anthropic/claude-opus-5.1");
    aggregator_full_id.provider = "openrouter".into();
    aggregator_full_id.context_window = 400_000;
    aggregator_full_id.max_tokens = 48_000;

    let expected_dashed = CrossSpecs {
        name: native_dashed.name.clone(),
        context_window: native_dashed.context_window,
        max_tokens: native_dashed.max_tokens,
        input: native_dashed.input.clone(),
        reasoning: native_dashed.reasoning,
    };
    let expected_exact_provider_id = CrossSpecs {
        name: exact_provider_id.name.clone(),
        context_window: exact_provider_id.context_window,
        max_tokens: exact_provider_id.max_tokens,
        input: exact_provider_id.input.clone(),
        reasoning: exact_provider_id.reasoning,
    };
    let expected_native_dashed_over_aggregator = CrossSpecs {
        name: native_dashed_over_aggregator.name.clone(),
        context_window: native_dashed_over_aggregator.context_window,
        max_tokens: native_dashed_over_aggregator.max_tokens,
        input: native_dashed_over_aggregator.input.clone(),
        reasoning: native_dashed_over_aggregator.reasoning,
    };

    let index = CrossSpecIndex::from_provider_models(vec![
        native_dashed,
        dashed_for_provider_exact,
        exact_provider_id,
        aggregator_full_id,
        native_dashed_over_aggregator,
    ]);

    assert_eq!(
        index.resolve("anthropic/claude-sonnet-5.5"),
        Some(ResolvedCrossSpecs {
            specs: &expected_dashed,
            adopt_name: true,
        })
    );
    assert_eq!(index.resolve("other/claude-sonnet-5.5"), None);
    assert_eq!(
        index.resolve("anthropic/claude-fable-5.2"),
        Some(ResolvedCrossSpecs {
            specs: &expected_exact_provider_id,
            adopt_name: true,
        })
    );
    assert_eq!(
        index.resolve("anthropic/claude-opus-5.1"),
        Some(ResolvedCrossSpecs {
            specs: &expected_native_dashed_over_aggregator,
            adopt_name: true,
        })
    );
}

#[test]
fn the_cross_index_reloads_when_the_provider_cache_file_changes() {
    // Pin that a replaced provider-cache snapshot is visible to the
    // next `get()` call so later Prime Inference parses see refreshed
    // catalog entries.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PROVIDER_CATALOG_CACHE_FILE);
    let snapshot = |id: &str| {
        json!({
            "url": "https://example.com/catalog",
            "scope": "public",
            "fetchedAt": 1,
            "payload": {"schemaVersion": 1, "models": [{
                "id": id, "name": id, "api": "openai-completions",
                "provider": "openai", "baseUrl": "https://api.openai.com/v1",
                "reasoning": true, "input": ["text"],
                "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 400_000, "maxTokens": 50_000,
            }]}
        })
    };
    std::fs::write(&path, snapshot("first-model").to_string()).unwrap();
    let lazy = LazyCrossSpecIndex::new(Some(path.clone()));
    let first = lazy.get();
    assert!(
        first.resolve("openai/first-model").is_some(),
        "the first snapshot is indexed"
    );
    assert!(
        first.resolve("openai/second-model").is_none(),
        "the second model is not in the first snapshot"
    );
    // The provider refresh replaces the file (a different mtime, or
    // the same mtime with a different length on coarse-mtime
    // filesystems).
    std::fs::write(
        &path,
        snapshot("first-model-second-model-longer").to_string(),
    )
    .unwrap();
    let second = lazy.get();
    assert!(
        second
            .resolve("openai/first-model-second-model-longer")
            .is_some(),
        "the replaced snapshot is indexed"
    );
}

#[test]
fn the_cross_index_loads_from_the_provider_cache_file() {
    let dir = tempfile::tempdir().unwrap();
    // The snapshot the chain's provider cache writes beside
    // models.json: url, scope, fetchedAt, and the validated payload.
    std::fs::write(
        dir.path().join(PROVIDER_CATALOG_CACHE_FILE),
        json!({
            "url": "https://example.com/catalog",
            "scope": "public",
            "fetchedAt": 1,
            "payload": {"schemaVersion": 1, "models": [{
                "id": "test-file-model", "name": "Test File Model",
                "api": "openai-completions", "provider": "openai",
                "baseUrl": "https://api.openai.com/v1",
                "reasoning": true,
                "input": ["text", "image"],
                "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 300_000, "maxTokens": 40_000,
            }]}
        })
        .to_string(),
    )
    .unwrap();
    let lazy = LazyCrossSpecIndex::new(Some(dir.path().join(PROVIDER_CATALOG_CACHE_FILE)));
    let index = lazy.get();
    let resolved = index
        .resolve("openai/test-file-model")
        .expect("the snapshot payload indexes by provider/id");
    assert!(resolved.adopt_name);
    let specs = resolved.specs;
    assert_eq!(specs.context_window, 300_000);
    assert_eq!(specs.max_tokens, 40_000);
    assert!(specs.input.contains(&ModelInput::Image));
    // The load happens once: a second read sees the same index.
    assert!(std::ptr::eq(
        specs,
        lazy.get()
            .resolve("OPENAI/Test-File-Model")
            .expect("same index")
            .specs
    ));
    // A missing file means an empty index.
    let empty = LazyCrossSpecIndex::new(Some(dir.path().join("nowhere")));
    assert!(empty.get().resolve("openai/test-file-model").is_none());
}

#[tokio::test]
async fn ensure_current_cross_specs_retries_after_concurrent_overwrite() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/models");
    let server = tokio::spawn(async move {
        let body = r#"{"kind":"overwrite"}"#;
        let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        while let Ok((mut s, _)) = listener.accept().await {
            let _ = s.read(&mut [0u8; 1024]).await;
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let creds = PrimeInferenceCredentials {
        api_key: "key-retry".into(),
        team_id: None,
    };
    let cache_path = dir.path().join(CACHE_FILE);
    let provider_path = dir.path().join(PROVIDER_CATALOG_CACHE_FILE);
    let scope = scope_key(&creds.api_key, "");
    let seed = json!({"url": url, "scope": scope, "fetchedAt": 1, "payload": {"kind": "initial"}});
    std::fs::write(&cache_path, seed.to_string()).unwrap();

    let timeout = Duration::from_secs(5);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let (entered, proceed) = (Mutex::new(Some(entered_tx)), Mutex::new(Some(proceed_rx)));
    let overwrite_pending = AtomicBool::new(true);
    let reparse_attempts = Arc::new(AtomicUsize::new(0));
    let p_attempts = Arc::clone(&reparse_attempts);
    let cross_specs = Arc::new(LazyCrossSpecIndex::new(Some(provider_path.clone())));
    let cross = Arc::clone(&cross_specs);
    let parse: crate::cache::CatalogParse<ParsedSnapshot> = Arc::new(move |payload, _| {
        let snap = |generation, window| {
            let mut m = template_model("openai/retry-model");
            m.context_window = window;
            Ok(ParsedSnapshot {
                cross_spec_generation: generation,
                models: Arc::new(vec![m]),
            })
        };
        if payload.get("kind").and_then(Value::as_str) == Some("overwrite")
            && overwrite_pending.swap(false, Ordering::SeqCst)
        {
            return snap(0, 200_000);
        }
        let (generation, _) = cross.current();
        if generation > 0 && p_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = entered.lock().unwrap().take().unwrap().send(());
            let rx = proceed.lock().unwrap().take().unwrap();
            rx.recv_timeout(timeout).unwrap();
        }
        snap(generation, if generation == 0 { 100_000 } else { 500_000 })
    });
    let catalog = Arc::new(PrimeInferenceCatalog {
        cache: CatalogCache::new(
            &url,
            Some(cache_path),
            Arc::new(CatalogFetcher::default()),
            parse,
        ),
        cross_specs,
        reparse_lock: Mutex::new(()),
    });

    assert_eq!(catalog.get(&creds).unwrap()[0].context_window, 100_000);
    std::fs::write(&provider_path, "{}").unwrap();
    let (c2, creds2) = (Arc::clone(&catalog), creds.clone());
    let get_task = tokio::task::spawn_blocking(move || c2.get(&creds2));
    tokio::time::timeout(timeout, entered_rx)
        .await
        .unwrap()
        .unwrap();
    let opts = RefreshOptions {
        force: true,
        ..RefreshOptions::default()
    };
    let overwritten = catalog.cache.refresh(&scope, opts).await.unwrap();
    assert_eq!(overwritten.models[0].context_window, 200_000);
    proceed_tx.send(()).unwrap();

    let updated = tokio::time::timeout(timeout, get_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(updated[0].context_window, 500_000);
    assert_eq!(reparse_attempts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[test]
fn anthropic_entries_get_cache_economics() {
    let compiled = transports::prime_inference_offline_entries();
    let mut value = payload(
        &compiled
            .iter()
            .map(|m| m.id.as_str())
            .take(60)
            .collect::<Vec<_>>(),
    );
    // A live-only anthropic entry (no compiled template): cache economics
    // default to the Anthropic 10%/125% catalog pricing, and the compat
    // gains the anthropic cache-control wire format.
    value
        .get_mut("data")
        .and_then(Value::as_array_mut)
        .unwrap()
        .push(wire_entry("anthropic/live-only-model", 2.0, 4.0));
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    let built =
        build_prime_inference_models(&compiled, &entries, false, None, &CrossSpecIndex::default())
            .expect("built");
    let anthropic = built
        .iter()
        .find(|m| m.id == "anthropic/live-only-model")
        .unwrap();
    assert!((anthropic.cost.cache_read.as_f64() - 0.2).abs() < 1e-9);
    assert!((anthropic.cost.cache_write.as_f64() - 2.5).abs() < 1e-9);
    assert!(anthropic
        .compat
        .as_ref()
        .unwrap()
        .raw
        .get("cacheControlFormat")
        .is_some_and(|v| v == "anthropic"));
}

#[test]
fn merge_swaps_the_prime_section() {
    let compiled = transports::compiled_models();
    let mut live = transports::prime_inference_offline_entries();
    live.truncate(3);
    let prime_count = compiled
        .iter()
        .filter(|model| model.provider == "prime-inference")
        .count();
    let merged = merge_prime_inference_models(compiled, Some(&live));
    assert_eq!(merged.len(), compiled.len() - prime_count + 3);
    let kept = merge_prime_inference_models(compiled, None);
    assert_eq!(kept.len(), compiled.len());
}

#[test]
fn parses_and_sanitizes_live_reasoning_declarations() {
    let value = json!({"data": [{
        "id": "z-ai/glm-5.3",
        "display_name": "GLM 5.3",
        "pricing": {"input_usd_per_mtok": 1.4, "output_usd_per_mtok": 4.4},
        "supported_parameters": ["max_tokens", "reasoning", "reasoning_effort", "tools", 42, null],
        "reasoning": {"supported_efforts": ["low", "high", "max", "high", null], "mandatory": true},
    }]});
    let entries = parse_prime_inference_model_catalog(&value, false).expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].supported_parameters,
        Some(
            ["max_tokens", "reasoning", "reasoning_effort", "tools"]
                .iter()
                .copied()
                .map(str::to_string)
                .collect()
        )
    );
    assert_eq!(
        entries[0].reasoning_efforts,
        Some(
            ["low", "high", "max"]
                .iter()
                .copied()
                .map(str::to_string)
                .collect(),
        )
    );
    assert_eq!(entries[0].reasoning_mandatory, Some(true));
}

fn declared_entry(
    supported: Option<&[&str]>,
    efforts: Option<&[&str]>,
    mandatory: Option<bool>,
) -> PrimeInferenceEntry {
    PrimeInferenceEntry {
        supported_parameters: supported
            .map(|parameters| parameters.iter().copied().map(str::to_string).collect()),
        reasoning_efforts: efforts
            .map(|levels| levels.iter().copied().map(str::to_string).collect()),
        reasoning_mandatory: mandatory,
        ..PrimeInferenceEntry::default()
    }
}

fn level_map(pairs: &[(ModelThinkingLevel, Option<&str>)]) -> ThinkingLevelMap {
    pairs
        .iter()
        .map(|(level, value)| (*level, value.map(str::to_string)))
        .collect()
}

#[test]
fn maps_declared_route_shapes_onto_reasoning_controls() {
    let mandatory_map = level_map(&[
        (ModelThinkingLevel::Off, None),
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, Some("low")),
        (ModelThinkingLevel::Medium, None),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, Some("max")),
    ]);
    let controls = prime_inference_reasoning_controls(&declared_entry(
        Some(&["reasoning", "reasoning_effort"]),
        Some(&["low", "high", "max"]),
        Some(true),
    ))
    .expect("effort route declares controls");
    assert!(controls.supports_reasoning_effort);
    assert_eq!(controls.thinking_format, None);
    assert_eq!(controls.thinking_level_map, Some(mandatory_map));

    let optional_map = level_map(&[
        (ModelThinkingLevel::Off, Some("none")),
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, None),
        (ModelThinkingLevel::Medium, None),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, Some("xhigh")),
        (ModelThinkingLevel::Max, None),
    ]);
    let controls = prime_inference_reasoning_controls(&declared_entry(
        Some(&["reasoning", "reasoning_effort"]),
        Some(&["xhigh", "high"]),
        None,
    ))
    .expect("effort route declares controls");
    assert!(controls.supports_reasoning_effort);
    assert_eq!(controls.thinking_level_map, Some(optional_map));

    let toggle_map = level_map(&[
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, None),
        (ModelThinkingLevel::Medium, None),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, None),
    ]);
    for efforts in [None, Some(&["high"][..])] {
        let controls = prime_inference_reasoning_controls(&declared_entry(
            Some(&["reasoning"]),
            efforts,
            None,
        ))
        .expect("toggle route declares controls");
        assert!(!controls.supports_reasoning_effort);
        assert_eq!(controls.thinking_format, Some(ThinkingFormat::Openrouter));
        assert_eq!(controls.thinking_level_map, Some(toggle_map.clone()));
    }

    let controls =
        prime_inference_reasoning_controls(&declared_entry(Some(&["max_tokens"]), None, None))
            .expect("reasoning-free route declares controls");
    assert!(!controls.supports_reasoning_effort);
    assert_eq!(controls.thinking_format, None);
    assert_eq!(controls.thinking_level_map, None);

    assert!(prime_inference_reasoning_controls(&declared_entry(None, None, None)).is_none());
}

/// A full-spec live route without reasoning declarations.
fn route_entry(id: &str) -> PrimeInferenceEntry {
    PrimeInferenceEntry {
        id: id.into(),
        input: 1.0,
        output: 2.0,
        context_window: Some(200_000),
        max_tokens: Some(20_000),
        vision: Some(true),
        reasoning: Some(false),
        ..PrimeInferenceEntry::default()
    }
}

fn effort_entry(id: &str) -> PrimeInferenceEntry {
    PrimeInferenceEntry {
        reasoning: Some(true),
        supported_parameters: Some(vec![
            "max_tokens".into(),
            "reasoning".into(),
            "reasoning_effort".into(),
        ]),
        reasoning_efforts: Some(vec!["low".into(), "high".into(), "max".into()]),
        reasoning_mandatory: Some(true),
        ..route_entry(id)
    }
}

fn toggle_entry(id: &str) -> PrimeInferenceEntry {
    PrimeInferenceEntry {
        reasoning: Some(true),
        supported_parameters: Some(vec![
            "max_tokens".into(),
            "reasoning".into(),
            "include_reasoning".into(),
        ]),
        ..route_entry(id)
    }
}

fn template_model(id: &str) -> Model {
    Model {
        id: id.into(),
        name: format!("Bundled {id}"),
        api: "openai-completions".into(),
        provider: "prime-inference".into(),
        base_url: PRIME_INFERENCE_BASE_URL.into(),
        reasoning: true,
        thinking_level_map: Some(
            [(ModelThinkingLevel::High, Some("high".to_string()))]
                .into_iter()
                .collect(),
        ),
        input: vec![ModelInput::Text],
        cost: ModelCost {
            input: JsNumber::from(9.0),
            output: JsNumber::from(10.0),
            cache_read: JsNumber::from(0.9),
            cache_write: JsNumber::from(11.25),
        },
        context_window: 100_000,
        max_tokens: 10_000,
        max_tokens_explicit: false,
        featured: Some(true),
        serving: None,
        headers: None,
        compat: Some(ModelCompat::from_kind(CompatKind::OpenAiCompletions(
            Box::new(OpenAiCompletionsCompat {
                supports_developer_role: Some(false),
                max_tokens_field: Some(pa_types::ai::MaxTokensField::MaxTokens),
                ..OpenAiCompletionsCompat::default()
            }),
        ))),
    }
}

/// The stale template: a bundled entry still carrying the zai thinking
/// format from before the catalog declared its controls.
fn stale_template(id: &str) -> Model {
    let mut stale = template_model(id);
    let mut raw = stale.compat.take().expect("template compat").raw;
    raw.insert("thinkingFormat".into(), serde_json::json!("zai"));
    stale.compat = Some(ModelCompat { raw });
    stale
}

fn compat_bool(model: &Model, key: &str) -> Option<bool> {
    model
        .compat
        .as_ref()
        .expect("live model carries compat")
        .raw
        .get(key)
        .and_then(serde_json::Value::as_bool)
}

fn compat_raw<'a>(model: &'a Model, key: &str) -> Option<&'a serde_json::Value> {
    model
        .compat
        .as_ref()
        .expect("live model carries compat")
        .raw
        .get(key)
}

#[test]
fn live_declarations_rebuild_reasoning_controls() {
    let built = build_prime_inference_models(
        &[stale_template("z-ai/glm-5.3")],
        &[effort_entry("z-ai/glm-5.3")],
        false,
        Some(0),
        &CrossSpecIndex::default(),
    )
    .expect("built");
    let live = &built[0];
    assert_eq!(compat_bool(live, "supportsReasoningEffort"), Some(true));
    assert_eq!(compat_raw(live, "thinkingFormat"), None);
    let expected: ThinkingLevelMap = [
        (ModelThinkingLevel::Off, None),
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, Some("low".to_string())),
        (ModelThinkingLevel::Medium, None),
        (ModelThinkingLevel::High, Some("high".to_string())),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, Some("max".to_string())),
    ]
    .into_iter()
    .collect();
    assert_eq!(live.thinking_level_map, Some(expected));

    let built = build_prime_inference_models(
        &[stale_template("z-ai/glm-4.7")],
        &[toggle_entry("z-ai/glm-4.7")],
        false,
        Some(0),
        &CrossSpecIndex::default(),
    )
    .expect("built");
    let live = &built[0];
    assert_eq!(compat_bool(live, "supportsReasoningEffort"), Some(false));
    assert_eq!(
        compat_raw(live, "thinkingFormat"),
        Some(&serde_json::json!("openrouter"))
    );
    let expected: ThinkingLevelMap = [
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, None),
        (ModelThinkingLevel::Medium, None),
        (ModelThinkingLevel::High, Some("high".to_string())),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, None),
    ]
    .into_iter()
    .collect();
    assert_eq!(live.thinking_level_map, Some(expected));

    let built = build_prime_inference_models(
        &[stale_template("z-ai/glm-5.3")],
        &[route_entry("z-ai/glm-5.3")],
        false,
        Some(0),
        &CrossSpecIndex::default(),
    )
    .expect("built");
    let live = &built[0];
    assert_eq!(compat_bool(live, "supportsReasoningEffort"), None);
    assert_eq!(
        compat_raw(live, "thinkingFormat"),
        Some(&serde_json::json!("zai"))
    );
    let expected: ThinkingLevelMap = [(ModelThinkingLevel::High, Some("high".to_string()))]
        .into_iter()
        .collect();
    assert_eq!(live.thinking_level_map, Some(expected));

    let mut reasoning_free = route_entry("qwen/qwen3-coder");
    reasoning_free.supported_parameters = Some(vec!["max_tokens".into()]);
    let built = build_prime_inference_models(
        &[stale_template("qwen/qwen3-coder")],
        &[reasoning_free],
        false,
        Some(0),
        &CrossSpecIndex::default(),
    )
    .expect("built");
    let live = &built[0];
    assert_eq!(compat_bool(live, "supportsReasoningEffort"), Some(false));
    assert_eq!(compat_raw(live, "thinkingFormat"), None);
    assert_eq!(live.thinking_level_map, None);

    // New live models without a template get the conservative default
    // plus their declared controls.
    let built = build_prime_inference_models(
        &[],
        &[effort_entry("vendor/new"), route_entry("vendor/plain")],
        false,
        Some(0),
        &CrossSpecIndex::default(),
    )
    .expect("built");
    let declared: Vec<Option<bool>> = built
        .iter()
        .map(|model| compat_bool(model, "supportsReasoningEffort"))
        .collect();
    assert_eq!(declared, vec![Some(true), Some(false)]);
}
