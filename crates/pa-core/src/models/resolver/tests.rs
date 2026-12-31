use super::*;

fn model(provider: &str, id: &str, name: &str) -> Model {
    serde_json::from_value(serde_json::json!({
        "id": id, "name": name, "api": "openai-completions", "provider": provider,
        "baseUrl": "", "reasoning": false, "input": [], "cost": {
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0
        },
        "contextWindow": 100_000, "maxTokens": 8192
    }))
    .unwrap()
}

fn catalog() -> Vec<Model> {
    vec![
        model("anthropic", "claude-sonnet-4-5", "Sonnet"),
        model("anthropic", "claude-sonnet-4-5-20250929", "Sonnet dated"),
        model("prime-inference", "z-ai/glm-5.3", "GLM"),
        model("openrouter", "openai/gpt-4o", "GPT-4o"),
    ]
}

#[test]
fn failover_candidates_order_by_catalog_after_current() {
    let mut catalog = catalog();
    catalog.push(model("zai", "z-ai/glm-5.3", "GLM via zai"));
    catalog.push(model("openrouter", "z-ai/glm-5.3", "GLM via openrouter"));
    // The prime-inference entry (catalog position 2) fails over to the
    // providers after it (openrouter first at position 3, zai at 4).
    let current = model("prime-inference", "z-ai/glm-5.3", "GLM");
    let candidates = failover_candidates(&current, &catalog);
    assert_eq!(
        candidates
            .iter()
            .map(|model| model.provider.as_str())
            .collect::<Vec<_>>(),
        vec!["openrouter", "zai"]
    );
    let current = model("openrouter", "z-ai/glm-5.3", "GLM");
    let candidates = failover_candidates(&current, &catalog);
    assert_eq!(
        candidates
            .iter()
            .map(|model| model.provider.as_str())
            .collect::<Vec<_>>(),
        vec!["zai", "prime-inference"]
    );
    let current = model("anthropic", "claude-sonnet-4-5", "Sonnet");
    assert!(failover_candidates(&current, &catalog).is_empty());
    // The current provider itself is never a candidate, even when the
    // catalog carries a second entry for it.
    let current = model("zai", "z-ai/glm-5.3", "GLM");
    let candidates = failover_candidates(&current, &catalog);
    assert!(candidates.iter().all(|model| model.provider != "zai"));
}

#[test]
fn exact_and_fuzzy_matching() {
    let catalog = catalog();
    let exact = find_exact_model_reference_match("anthropic/claude-sonnet-4-5", &catalog);
    assert_eq!(exact.map(|m| m.id.as_str()), Some("claude-sonnet-4-5"));
    assert_eq!(
        fuzzy_exact("claude-sonnet", &catalog).map(|m| m.id.as_str()),
        Some("claude-sonnet-4-5")
    );
    // Aliases beat dated versions in fuzzy matching.
    let fuzzy = fuzzy_match_model("claude-sonnet", &catalog);
    assert_eq!(fuzzy.map(|m| m.id.as_str()), Some("claude-sonnet-4-5"));
    // An empty pattern matches nothing instead of every model.
    assert!(fuzzy_match_model(" ", &catalog).is_none());
    assert!(resolve_cli_model(None, ":high", &catalog).error.is_some());
}

#[test]
fn alias_detection_handles_multibyte_ids() {
    assert!(is_alias("éabcdefgh"));
    assert!(is_alias("model-2025092é"));
    assert!(!is_alias("claude-sonnet-4-5-20250929"));
    let catalog = vec![model("custom", "éabcdefgh", "Accented")];
    assert_eq!(
        fuzzy_match_model("abc", &catalog).map(|m| m.id.as_str()),
        Some("éabcdefgh")
    );
}

#[test]
fn cli_provider_model_resolution() {
    let catalog = catalog();
    let resolved = resolve_cli_model(Some("anthropic"), "claude-sonnet-4-5", &catalog);
    assert!(resolved.error.is_none());
    assert_eq!(
        resolved.model.as_ref().map(|m| m.id.as_str()),
        Some("claude-sonnet-4-5")
    );

    let inferred = resolve_cli_model(None, "anthropic/claude-sonnet-4-5", &catalog);
    assert!(inferred.error.is_none());
    assert_eq!(
        inferred.model.as_ref().map(|m| m.provider.as_str()),
        Some("anthropic")
    );

    let unknown = resolve_cli_model(Some("nope"), "x", &catalog);
    assert!(unknown.error.unwrap().contains("Unknown provider"));

    let missing = resolve_cli_model(Some("anthropic"), "missing-model", &catalog);
    assert_eq!(
        missing.model.as_ref().map(|m| m.id.as_str()),
        Some("missing-model")
    );
    assert!(missing.warning.unwrap().contains("Using custom model id"));
}

#[test]
fn openrouter_slash_ids_resolve_without_provider_inference() {
    let catalog = catalog();
    let resolved = resolve_cli_model(None, "openai/gpt-4o", &catalog);
    assert!(resolved.error.is_none());
    assert_eq!(
        resolved.model.as_ref().map(|m| m.provider.as_str()),
        Some("openrouter")
    );
}

#[test]
fn fallback_model_uses_the_private_template_for_private_ids() {
    // No private route listed (an unentitled account): the bundled
    // private template still serves.
    let catalog = catalog();
    let fallback = build_fallback_model("prime-inference", "internal/glm-5.9-turbo", &catalog);
    let fallback = fallback.expect("private template exists");
    assert_eq!(fallback.id, "internal/glm-5.9-turbo");
    // Inherited the private template's compat (max_tokens field).
    assert!(fallback.compat.is_some());
    // Inherited the private template's ZERO pricing: an unknown
    // internal id must never bill the public provider default's rate.
    assert_eq!(fallback.cost.input.0, 0.0);
    assert_eq!(fallback.cost.output.0, 0.0);
}

/// TS regression (#2459): Prime Inference rejects `enable_thinking`
/// with a 400, so a fallback model — public or private — must never
/// inherit the zai thinking format from its template.
#[test]
fn fallback_models_never_inherit_the_zai_thinking_format() {
    use pa_ai::types::ModelExt;
    use pa_types::ai::{CompatKind, ThinkingFormat};
    let mut catalog: Vec<Model> =
        vec![
            pa_ai::models_generated::get_model("prime-inference", "z-ai/glm-5.3")
                .expect("the compiled prime-inference default")
                .clone(),
        ];
    catalog.extend(private_prime_inference_models());
    for model_id in ["z-ai/glm-9", "internal/glm-5.9-turbo"] {
        let fallback = build_fallback_model("prime-inference", model_id, &catalog)
            .unwrap_or_else(|| panic!("{model_id} has a fallback template"));
        let Some(CompatKind::OpenAiCompletions(compat)) = fallback.compat_kind() else {
            panic!("{model_id}: fallback inherits a compat object");
        };
        assert_ne!(
            compat.thinking_format,
            Some(ThinkingFormat::Zai),
            "{model_id}: fallback must not inherit the zai thinking format"
        );
    }
}

#[test]
fn initial_model_prefers_cli_flags() {
    let catalog = catalog();
    let options = InitialModelOptions {
        cli_provider: Some("anthropic"),
        cli_model: Some("claude-sonnet-4-5"),
        default_provider: Some("openrouter"),
        default_model_id: Some("openai/gpt-4o"),
        all_models: &catalog,
        available_models: &catalog,
        live_models: &[],
    };
    let model = find_initial_model(&options).expect("flagged model resolves");
    assert_eq!(model.provider, "anthropic");
    assert_eq!(model.id, "claude-sonnet-4-5");
}

#[test]
fn initial_model_saved_default_wins_over_featured_default() {
    let catalog = catalog();
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: Some("anthropic"),
        default_model_id: Some("claude-sonnet-4-5"),
        all_models: &catalog,
        available_models: &catalog,
        live_models: &[],
    };
    let model = find_initial_model(&options).expect("saved default resolves");
    assert_eq!(model.provider, "anthropic");
    assert_eq!(model.id, "claude-sonnet-4-5");
}

#[test]
fn initial_model_rebuilds_missing_saved_id_on_template() {
    let catalog = catalog();
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: Some("anthropic"),
        default_model_id: Some("claude-future-model"),
        all_models: &catalog,
        available_models: &catalog,
        live_models: &[],
    };
    let model = find_initial_model(&options).expect("template rebuild resolves");
    assert_eq!(model.provider, "anthropic");
    assert_eq!(model.id, "claude-future-model");
}

#[test]
fn initial_model_falls_back_to_featured_then_first_available() {
    let catalog = catalog();
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: None,
        default_model_id: None,
        all_models: &catalog,
        available_models: &catalog,
        live_models: &[],
    };
    let model = find_initial_model(&options).expect("featured default resolves");
    assert_eq!(model.provider, "prime-inference");
    assert_eq!(model.id, "z-ai/glm-5.3");
    let available: Vec<Model> = catalog
        .iter()
        .filter(|model| model.provider == "anthropic")
        .cloned()
        .collect();
    let fallback = InitialModelOptions {
        available_models: &available,
        ..options
    };
    let model = find_initial_model(&fallback).expect("first available resolves");
    assert_eq!(model.provider, "anthropic");
    assert_eq!(model.id, "claude-sonnet-4-5");
    let empty = InitialModelOptions {
        available_models: &[],
        ..options
    };
    assert_eq!(find_initial_model(&empty), None);
}
#[test]
fn a_default_the_live_catalog_lacks_falls_back_to_the_first_served_model() {
    // The saved default names a model the endpoint does not serve; the
    // first live-served model of the same provider substitutes.
    let live = vec![model(
        "prime-inference",
        "internal/glm-5.3-fast",
        "GLM Fast",
    )];
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: Some("prime-inference"),
        default_model_id: Some("z-ai/glm-5.3"),
        all_models: &live,
        available_models: &live,
        live_models: &live,
    };
    let resolved = find_initial_model(&options).expect("the live fallback resolves");
    assert_eq!(
        resolved.id, "internal/glm-5.3-fast",
        "the first live model substitutes"
    );
}

#[test]
fn no_default_with_glm_53_unserved_prefers_a_live_prime_inference_model() {
    // The compiled default is absent from the live endpoint (a serving
    // gap); with no saved default, a fallback-eligible live Prime Inference
    // model wins over another provider's default — never route an install
    // to a provider it may have no credentials for, and never silently pick
    // `claude-fable-*` even when it sorts first.
    let live = vec![
        model(
            "prime-inference",
            "anthropic/claude-fable-5",
            "Claude Fable 5",
        ),
        model("prime-inference", "google/gemini-4-neon", "Gemini 4 Neon"),
    ];
    let available = vec![
        model("amazon-bedrock", "amazon.nova-2-lite-v1:0", "Nova 2 Lite"),
        model(
            "prime-inference",
            "anthropic/claude-fable-5",
            "Claude Fable 5",
        ),
        model("prime-inference", "google/gemini-4-neon", "Gemini 4 Neon"),
    ];
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: None,
        default_model_id: None,
        all_models: &available,
        available_models: &available,
        live_models: &live,
    };
    let resolved = find_initial_model(&options).expect("the live preference resolves");
    assert_eq!(
        resolved.provider, "prime-inference",
        "a live Prime Inference model beats another provider's default"
    );
    assert_eq!(
        resolved.id, "google/gemini-4-neon",
        "Fable sorting first must be skipped in favor of a non-Fable live model"
    );
}

#[test]
fn provider_scoped_chain_never_overrides_with_live_prime_inference_model() {
    // When `available_models` is scoped to a specific provider (e.g.
    // `--provider anthropic`), live Prime Inference models outside that
    // scope must never override the scoped provider's default.
    let live = vec![model("prime-inference", "anthropic/claude-fable-5", "Live")];
    let available = vec![
        model("anthropic", "claude-sonnet-4-5", "Sonnet"),
        model("anthropic", "claude-opus-4-7", "Opus"),
    ];
    let preferred =
        find_preferred_default_model(&available, &live).expect("the anthropic default resolves");
    assert_eq!(preferred.provider, "anthropic");
    assert_eq!(preferred.id, "claude-opus-4-7");

    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: None,
        default_model_id: None,
        all_models: &available,
        available_models: &available,
        live_models: &live,
    };
    let resolved = find_initial_model(&options).expect("the scoped default resolves");
    assert_eq!(resolved.provider, "anthropic");
    assert_eq!(resolved.id, "claude-opus-4-7");
}

#[test]
fn a_private_default_the_team_no_longer_entitles_skips_the_live_fallback() {
    // A private default that lost its entitlement is a team miss, not an
    // endpoint miss: the chain falls to the preferred default (or the
    // first available), never an arbitrary live entry.
    let live = vec![
        model("prime-inference", "anthropic/claude-something", "Live"),
        model("prime-inference", "z-ai/glm-5.3", "Compiled Default"),
    ];
    let available = vec![model("prime-inference", "z-ai/glm-5.3", "Compiled Default")];
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: Some("prime-inference"),
        default_model_id: Some("internal/glm-5.3-fast"),
        all_models: &live,
        available_models: &available,
        live_models: &live,
    };
    let resolved = find_initial_model(&options).expect("the preferred default resolves");
    assert_eq!(
        resolved.id, "z-ai/glm-5.3",
        "a lost private entitlement lands on the preferred default, not a live entry"
    );
}

#[test]
fn unavailable_configured_model_never_falls_back_alphabetically_to_claude_fable() {
    let live = vec![
        model(
            "prime-inference",
            "anthropic/claude-fable-5",
            "Claude Fable 5",
        ),
        model(
            "prime-inference",
            "anthropic/claude-fable-5.1",
            "Claude Fable 5.1",
        ),
        model(
            "prime-inference",
            "anthropic/claude-opus-5.5",
            "Claude Opus 5.5",
        ),
        model("prime-inference", "google/gemini-4-neon", "Gemini 4 Neon"),
    ];
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: Some("prime-inference"),
        default_model_id: Some("retired/unavailable-model"),
        all_models: &live,
        available_models: &live,
        live_models: &live,
    };
    let initial = find_initial_model(&options).expect("non-Fable fallback resolves");
    assert_eq!(initial.provider, "prime-inference");
    assert_eq!(
        initial.id, "anthropic/claude-opus-5.5",
        "unavailable configured default must skip claude-fable-* sorting first"
    );
    let startup = find_startup_model(&options).expect("startup fallback resolves");
    assert_eq!(startup.id, "anthropic/claude-opus-5.5");

    let fable_only = vec![
        model(
            "prime-inference",
            "anthropic/claude-fable-5",
            "Claude Fable 5",
        ),
        model(
            "prime-inference",
            "anthropic/claude-fable-5.1",
            "Claude Fable 5.1",
        ),
    ];
    let fable_only_options = InitialModelOptions {
        all_models: &fable_only,
        available_models: &fable_only,
        live_models: &fable_only,
        ..options
    };
    assert_eq!(
        find_initial_model(&fable_only_options),
        None,
        "unavailable configured model must never silently choose Fable"
    );
    assert_eq!(
        find_startup_model(&fable_only_options),
        None,
        "startup resolver must never silently choose Fable"
    );

    let unauth_options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: None,
        default_model_id: None,
        all_models: &live,
        available_models: &[],
        live_models: &[],
    };
    let unauth = find_startup_model(&unauth_options).expect("non-Fable unauth fallback");
    assert_eq!(unauth.id, "anthropic/claude-opus-5.5");
}

#[test]
fn explicit_claude_fable_selection_is_preserved() {
    let live = vec![
        model(
            "prime-inference",
            "anthropic/claude-fable-5",
            "Claude Fable 5",
        ),
        model("prime-inference", "google/gemini-4-neon", "Gemini 4 Neon"),
    ];
    let saved = find_startup_model(&InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: Some("prime-inference"),
        default_model_id: Some("anthropic/claude-fable-5"),
        all_models: &live,
        available_models: &live,
        live_models: &live,
    })
    .expect("explicit saved Fable resolves");
    assert_eq!(saved.id, "anthropic/claude-fable-5");

    let flagged = find_startup_model(&InitialModelOptions {
        cli_provider: Some("prime-inference"),
        cli_model: Some("anthropic/claude-fable-5"),
        default_provider: None,
        default_model_id: None,
        all_models: &live,
        available_models: &live,
        live_models: &live,
    })
    .expect("explicit flagged Fable resolves");
    assert_eq!(flagged.id, "anthropic/claude-fable-5");
}

#[test]
fn find_startup_model_prefers_default_over_first_catalog_entry_without_auth() {
    let all = vec![
        model(
            "amazon-bedrock",
            "anthropic.claude-3-haiku",
            "Bedrock Haiku",
        ),
        model("prime-inference", "z-ai/glm-5.3", "GLM 5.3"),
    ];
    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: None,
        default_model_id: None,
        all_models: &all,
        available_models: &[],
        live_models: &[],
    };
    let resolved = find_startup_model(&options).expect("startup model resolves");
    assert_eq!(
        (resolved.provider.as_str(), resolved.id.as_str()),
        ("prime-inference", "z-ai/glm-5.3")
    );
}

#[test]
fn preferred_default_selects_intellect_4_over_other_prime_inference_models() {
    let available = vec![
        model("anthropic", "claude-opus-4-7", "Opus"),
        model("prime-inference", "z-ai/glm-5.3", "GLM 5.3"),
        model(
            "prime-inference",
            "PrimeIntellect/INTELLECT-4",
            "INTELLECT-4",
        ),
    ];
    let live = vec![
        model("prime-inference", "z-ai/glm-5.3", "GLM 5.3"),
        model(
            "prime-inference",
            "PrimeIntellect/INTELLECT-4",
            "INTELLECT-4",
        ),
    ];
    let preferred =
        find_preferred_default_model(&available, &live).expect("preferred default resolves");
    assert_eq!(preferred.provider, "prime-inference");
    assert_eq!(preferred.id, "PrimeIntellect/INTELLECT-4");

    let options = InitialModelOptions {
        cli_provider: None,
        cli_model: None,
        default_provider: None,
        default_model_id: None,
        all_models: &available,
        available_models: &available,
        live_models: &live,
    };
    let initial = find_initial_model(&options).expect("initial model resolves");
    assert_eq!(initial.provider, "prime-inference");
    assert_eq!(initial.id, "PrimeIntellect/INTELLECT-4");
}

#[test]
fn fallback_model_prefers_compiled_fallback_when_default_absent() {
    let mut first = model("prime-inference", "acme/small-model", "Small");
    first.context_window = 8_192;
    let mut compiled_fallback = model("prime-inference", "z-ai/glm-5.3", "GLM 5.3");
    compiled_fallback.context_window = 200_000;
    let mut default_model = model(
        "prime-inference",
        "PrimeIntellect/INTELLECT-4",
        "INTELLECT-4",
    );
    default_model.context_window = 1_048_576;

    let without_default = vec![first.clone(), compiled_fallback.clone()];
    let rebuilt = build_fallback_model("prime-inference", "custom/public-id", &without_default)
        .expect("fallback model resolves");
    assert_eq!(rebuilt.id, "custom/public-id");
    assert_eq!(rebuilt.context_window, 200_000);

    let with_default = vec![first, compiled_fallback, default_model];
    let rebuilt_default =
        build_fallback_model("prime-inference", "custom/public-id", &with_default)
            .expect("fallback model resolves");
    assert_eq!(rebuilt_default.id, "custom/public-id");
    assert_eq!(rebuilt_default.context_window, 1_048_576);
}

#[test]
fn fallback_models_stay_text_only_even_when_template_is_multimodal() {
    let mut private_vision = model("prime-inference", "internal/vision-route", "Vision Private");
    private_vision.input = vec![
        pa_types::ai::ModelInput::Text,
        pa_types::ai::ModelInput::Image,
        pa_types::ai::ModelInput::Video,
    ];
    let mut public_vision = model(
        "prime-inference",
        PRIME_INFERENCE_DEFAULT_MODEL_ID,
        "Vision Default",
    );
    public_vision.input = vec![
        pa_types::ai::ModelInput::Text,
        pa_types::ai::ModelInput::Image,
    ];
    let available = vec![private_vision, public_vision];

    let private_fallback =
        build_fallback_model("prime-inference", "internal/unlisted-text-only", &available)
            .expect("private fallback resolves");
    assert_eq!(private_fallback.id, "internal/unlisted-text-only");
    assert_eq!(private_fallback.input, vec![pa_types::ai::ModelInput::Text]);

    let public_fallback =
        build_fallback_model("prime-inference", "custom/unlisted-public", &available)
            .expect("public fallback resolves");
    assert_eq!(public_fallback.id, "custom/unlisted-public");
    assert_eq!(public_fallback.input, vec![pa_types::ai::ModelInput::Text]);
}
