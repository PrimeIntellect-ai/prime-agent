//! Model resolution, scoping, and CLI selection.

use pa_agent::types::ThinkingLevel;
use pa_types::ai::Model;

use super::prime_inference::{is_private_prime_inference_model, private_prime_inference_models};

pub use pa_types::ai::{
    PRIME_INFERENCE_COMPILED_FALLBACK_MODEL_ID, PRIME_INFERENCE_DEFAULT_MODEL_ID,
};

pub fn default_model_per_provider(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "amazon-bedrock" => "us.anthropic.claude-opus-4-6-v1",
        "anthropic" => "claude-opus-4-7",
        "openai" | "azure-openai-responses" | "github-copilot" => "gpt-5.4",
        "openai-codex" => "gpt-5.5",
        "prime-inference" => PRIME_INFERENCE_DEFAULT_MODEL_ID,
        "deepseek" => "deepseek-v4-pro",
        "google" => "gemini-4-neon",
        "google-vertex" => "gemini-3.1-pro-preview",
        "openrouter" => "moonshotai/kimi-k2.6",
        "vercel-ai-gateway" => "zai/glm-5.1",
        "xai" => "grok-4.20-0309-reasoning",
        "groq" => "openai/gpt-oss-120b",
        "cerebras" => "gpt-oss-120b",
        "zai" => "glm-5.3",
        "mistral" => "devstral-medium-latest",
        "minimax" | "minimax-cn" => "MiniMax-M2.7",
        "moonshotai" | "moonshotai-cn" | "opencode" | "opencode-go" => "kimi-k2.6",
        "huggingface" => "moonshotai/Kimi-K2.6",
        "fireworks" => "accounts/fireworks/models/kimi-k2p6",
        "kimi-coding" => "kimi-for-coding",
        "cloudflare-workers-ai" => "@cf/moonshotai/kimi-k2.6",
        "cloudflare-ai-gateway" => "claude-sonnet-4.5",
        "xiaomi" | "xiaomi-token-plan-cn" | "xiaomi-token-plan-ams" | "xiaomi-token-plan-sgp" => {
            "mimo-v2.5-pro"
        }
        _ => return None,
    })
}

/// True when a model id looks like an alias (no date suffix).
fn is_alias(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    let bytes = id.as_bytes();
    bytes.len() < 9
        || bytes[bytes.len() - 9] != b'-'
        || !bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
}

/// Exact reference match: canonical provider/id, provider/id split, or an
/// unambiguous bare id.
#[must_use]
pub fn find_exact_model_reference_match<'a>(
    model_reference: &str,
    available_models: &'a [Model],
) -> Option<&'a Model> {
    let trimmed = model_reference.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.to_lowercase();
    let canonical: Vec<&Model> = available_models
        .iter()
        .filter(|model| format!("{}/{}", model.provider, model.id).to_lowercase() == normalized)
        .collect();
    if canonical.len() == 1 {
        return Some(canonical[0]);
    }
    if canonical.len() > 1 {
        return None;
    }
    if let Some(slash) = trimmed.find('/') {
        let provider = trimmed[..slash].trim();
        let model_id = trimmed[slash + 1..].trim();
        if !provider.is_empty() && !model_id.is_empty() {
            let provider_matches: Vec<&Model> = available_models
                .iter()
                .filter(|model| {
                    model.provider.to_lowercase() == provider.to_lowercase()
                        && model.id.to_lowercase() == model_id.to_lowercase()
                })
                .collect();
            if provider_matches.len() == 1 {
                return Some(provider_matches[0]);
            }
            if provider_matches.len() > 1 {
                return None;
            }
        }
    }
    let id_matches: Vec<&Model> = available_models
        .iter()
        .filter(|model| model.id.to_lowercase() == normalized)
        .collect();
    if id_matches.len() == 1 {
        Some(id_matches[0])
    } else {
        None
    }
}

fn fuzzy_match_model<'a>(pattern: &str, available_models: &'a [Model]) -> Option<&'a Model> {
    if pattern.trim().is_empty() {
        return None;
    }
    let normalized = pattern.to_lowercase();
    let matches: Vec<&Model> = available_models
        .iter()
        .filter(|model| {
            model.id.to_lowercase().contains(&normalized)
                || model.name.to_lowercase().contains(&normalized)
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    let (aliases, dated): (Vec<&Model>, Vec<&Model>) =
        matches.into_iter().partition(|model| is_alias(&model.id));
    let pool = if aliases.is_empty() { dated } else { aliases };
    pool.into_iter().max_by(|a, b| a.id.cmp(&b.id))
}

/// Rebuild an unknown id on a provider template (custom/unlisted models).
#[must_use]
pub fn build_fallback_model(
    provider: &str,
    model_id: &str,
    available_models: &[Model],
) -> Option<Model> {
    let provider_models: Vec<&Model> = available_models
        .iter()
        .filter(|model| model.provider == provider)
        .collect();
    if provider_models.is_empty() {
        return None;
    }
    // Private ids must inherit a private-route template: a listed private
    // route, else the bundled one (the catalog lists private routes only
    // for an entitled account).
    let mut model = if is_private_prime_inference_model(&Model {
        id: model_id.to_string(),
        provider: provider.to_string(),
        ..wire_skeleton()
    }) {
        provider_models
            .iter()
            .copied()
            .find(|model| {
                is_private_prime_inference_model(&Model {
                    id: model.id.clone(),
                    provider: model.provider.clone(),
                    ..wire_skeleton()
                })
            })
            .cloned()
            .or_else(|| private_prime_inference_models().into_iter().next())?
    } else {
        let default_id = default_model_per_provider(provider)?;
        provider_models
            .iter()
            .copied()
            .find(|model| model.id == default_id)
            .or_else(|| {
                (provider == "prime-inference")
                    .then(|| {
                        provider_models
                            .iter()
                            .copied()
                            .find(|model| model.id == PRIME_INFERENCE_COMPILED_FALLBACK_MODEL_ID)
                    })
                    .flatten()
            })
            .unwrap_or(provider_models[0])
            .clone()
    };
    model.id = model_id.to_string();
    model.name = model_id.to_string();
    // Unlisted fallback IDs must not inherit vision/video modalities from a
    // multimodal template, which would falsely advertise image/video input.
    model.input = vec![pa_types::ai::ModelInput::Text];
    Some(model)
}

fn wire_skeleton() -> Model {
    serde_json::from_value(serde_json::json!({
        "id": "", "name": "", "api": "openai-completions", "provider": "",
        "baseUrl": "", "reasoning": false, "input": [], "cost": {
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0
        },
        "contextWindow": 0, "maxTokens": 0
    }))
    .expect("skeleton model serializes")
}

/// True when `model` belongs to the `claude-fable-*` family, which must never
/// be chosen implicitly by an alphabetical or first-entry fallback. Explicit
/// user selections (CLI flags or an available saved default) are unaffected.
fn is_excluded_fallback_model(model: &Model) -> bool {
    model.id.to_ascii_lowercase().contains("claude-fable-")
}

/// First model eligible for an implicit fallback (excludes `claude-fable-*` so
/// alphabetical catalog order never silently selects Fable).
#[must_use]
pub fn first_fallback_model(models: &[Model]) -> Option<Model> {
    models
        .iter()
        .find(|model| !is_excluded_fallback_model(model))
        .cloned()
}

/// Preferred default: prime-inference INTELLECT-4 first, then live
/// prime-inference models present in `available_models` (excluding
/// `claude-fable-*`), then per-provider defaults.
#[must_use]
pub fn find_preferred_default_model(
    available_models: &[Model],
    live_models: &[Model],
) -> Option<Model> {
    if let Some(model) = available_models.iter().find(|model| {
        model.provider == "prime-inference" && model.id == PRIME_INFERENCE_DEFAULT_MODEL_ID
    }) {
        return Some(model.clone());
    }
    // The compiled Prime Inference default or fallback may be absent
    // from the live endpoint — a serving gap, not a user choice. Any fallback-
    // eligible live Prime Inference model present in `available_models` (never
    // Fable) beats another provider's default: routing a Prime Inference
    // install to a provider it may have no credentials for (the Nova 2 Lite
    // pick on Bedrock) is always wrong, while requiring membership in
    // `available_models` ensures this preference never overrides an explicit
    // provider scope.
    if let Some(configured) = live_models
        .iter()
        .filter(|model| model.provider == "prime-inference" && !is_excluded_fallback_model(model))
        .find_map(|live| {
            available_models
                .iter()
                .find(|model| model.provider == live.provider && model.id == live.id)
        })
    {
        return Some(configured.clone());
    }
    if let Some(model) = available_models.iter().find(|model| {
        model.provider == "prime-inference"
            && model.id == PRIME_INFERENCE_COMPILED_FALLBACK_MODEL_ID
    }) {
        return Some(model.clone());
    }
    available_models
        .iter()
        .find(|model| default_model_per_provider(&model.provider).is_some_and(|id| model.id == id))
        .cloned()
}

pub(crate) fn is_valid_thinking_level(value: &str) -> bool {
    matches!(
        value,
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

fn parse_thinking_level(value: &str) -> Option<ThinkingLevel> {
    match value {
        "off" => Some(ThinkingLevel::Off),
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

struct ParsedModelResult<'a> {
    model: Option<&'a Model>,
    thinking_level: Option<ThinkingLevel>,
    warning: Option<String>,
}

/// `model:level` parsing; colon-suffixed ids (`OpenRouter` `:exacto`) fall
/// through when the suffix is not a valid level.
fn parse_model_pattern<'a>(
    pattern: &str,
    available_models: &'a [Model],
    strict: bool,
) -> ParsedModelResult<'a> {
    if let Some(exact) = fuzzy_exact(pattern, available_models) {
        return ParsedModelResult {
            model: Some(exact),
            thinking_level: None,
            warning: None,
        };
    }
    let Some(last_colon) = pattern.rfind(':') else {
        return ParsedModelResult {
            model: None,
            thinking_level: None,
            warning: None,
        };
    };
    let prefix = &pattern[..last_colon];
    let suffix = &pattern[last_colon + 1..];
    if is_valid_thinking_level(suffix) {
        let result = parse_model_pattern(prefix, available_models, strict);
        if result.model.is_some() {
            return ParsedModelResult {
                model: result.model,
                thinking_level: Some(parse_thinking_level(suffix).expect("validated")),
                warning: result.warning,
            };
        }
        return result;
    }
    if strict {
        return ParsedModelResult {
            model: None,
            thinking_level: None,
            warning: None,
        };
    }
    let result = parse_model_pattern(prefix, available_models, strict);
    if result.model.is_some() {
        return ParsedModelResult {
            model: result.model,
            thinking_level: None,
            warning: Some(format!(
                "Invalid thinking level \"{suffix}\" in pattern \"{pattern}\". Using default instead."
            )),
        };
    }
    result
}

/// Exact match first, then fuzzy (`tryMatchModel`).
fn fuzzy_exact<'a>(pattern: &str, available_models: &'a [Model]) -> Option<&'a Model> {
    find_exact_model_reference_match(pattern, available_models)
        .or_else(|| fuzzy_match_model(pattern, available_models))
}

#[derive(Debug, Default)]
pub struct ResolveCliModelResult {
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

/// Resolve one model from `--provider`/`--model` flags against the full
/// catalog (not just auth-configured models).
#[must_use]
pub fn resolve_cli_model(
    cli_provider: Option<&str>,
    cli_model: &str,
    all_models: &[Model],
) -> ResolveCliModelResult {
    let mut result = ResolveCliModelResult::default();
    if all_models.is_empty() {
        result.error = Some(
            "No models available. Check your installation or add models to models.json."
                .to_string(),
        );
        return result;
    }
    let mut provider = None;
    if let Some(cli_provider) = cli_provider {
        let canonical = all_models
            .iter()
            .find(|model| model.provider.to_lowercase() == cli_provider.to_lowercase())
            .map(|model| model.provider.clone());
        if let Some(p) = canonical {
            provider = Some(p);
        } else {
            result.error = Some(format!(
                "Unknown provider \"{cli_provider}\". Use \"prime-agent model list\" to see available providers/models."
            ));
            return result;
        }
    }

    let mut pattern = cli_model.to_string();
    let mut inferred_provider = false;
    if provider.is_none() {
        if let Some(slash) = cli_model.find('/') {
            let maybe_provider = &cli_model[..slash];
            let canonical = all_models
                .iter()
                .find(|model| model.provider.to_lowercase() == maybe_provider.to_lowercase())
                .map(|model| model.provider.clone());
            if let Some(p) = canonical {
                provider = Some(p);
                pattern = cli_model[slash + 1..].to_string();
                inferred_provider = true;
            }
        }
    }

    // Exact matches without provider inference (ids that contain slashes).
    if provider.is_none() {
        let lower = cli_model.to_lowercase();
        let exact = all_models
            .iter()
            .find(|model| {
                model.id.to_lowercase() == lower
                    || format!("{}/{}", model.provider, model.id).to_lowercase() == lower
            })
            .cloned();
        if let Some(model) = exact {
            result.model = Some(model);
            return result;
        }
    }

    if let Some(provider) = &provider {
        if cli_provider.is_some() {
            let prefix = format!("{provider}/");
            if pattern.to_lowercase().starts_with(&prefix.to_lowercase()) {
                pattern = pattern[prefix.len()..].to_string();
            }
        }
    }

    let candidates: Vec<&Model> = match &provider {
        Some(provider) => all_models
            .iter()
            .filter(|model| model.provider == *provider)
            .collect(),
        None => all_models.iter().collect(),
    };
    // Scope to the candidate slice for pattern parsing.
    let candidate_refs: Vec<Model> = candidates.into_iter().cloned().collect();
    let parsed = parse_model_pattern(&pattern, &candidate_refs, true);
    if let Some(model) = parsed.model {
        return ResolveCliModelResult {
            model: Some(model.clone()),
            thinking_level: parsed.thinking_level,
            warning: parsed.warning,
            error: None,
        };
    }

    if inferred_provider {
        let lower = cli_model.to_lowercase();
        let exact = all_models
            .iter()
            .find(|model| {
                model.id.to_lowercase() == lower
                    || format!("{}/{}", model.provider, model.id).to_lowercase() == lower
            })
            .cloned();
        if let Some(model) = exact {
            result.model = Some(model);
            return result;
        }
        let fallback = parse_model_pattern(cli_model, all_models, true);
        if fallback.model.is_some() {
            return ResolveCliModelResult {
                model: fallback.model.cloned(),
                thinking_level: fallback.thinking_level,
                warning: fallback.warning,
                error: None,
            };
        }
    }

    if let Some(provider) = &provider {
        if let Some(fallback_model) = build_fallback_model(provider, &pattern, all_models) {
            let fallback_warning = match parsed.warning {
                Some(warning) => format!(
                    "{warning} Model \"{pattern}\" not found for provider \"{provider}\". Using custom model id."
                ),
                None => format!(
                    "Model \"{pattern}\" not found for provider \"{provider}\". Using custom model id."
                ),
            };
            return ResolveCliModelResult {
                model: Some(fallback_model),
                thinking_level: None,
                warning: Some(fallback_warning),
                error: None,
            };
        }
    }

    let display = match &provider {
        Some(provider) => format!("{provider}/{pattern}"),
        None => cli_model.to_string(),
    };
    result.error = Some(format!(
        "Model \"{display}\" not found. Use \"prime-agent model list\" to see available models."
    ));
    result
}

/// Provider-failover candidates for `current`: the other providers serving
/// the same model id, in catalog order starting after `current`'s provider,
/// one per provider. The caller passes the auth-configured catalog so
/// unconfigured providers never surprise the user with a switch.
#[must_use]
pub fn failover_candidates(current: &Model, available: &[Model]) -> Vec<Model> {
    // Same model id, other providers: first catalog entry wins per provider.
    let mut candidates: Vec<&Model> = Vec::new();
    for model in available
        .iter()
        .filter(|model| model.id == current.id && model.provider != current.provider)
    {
        if !candidates
            .iter()
            .any(|candidate| candidate.provider == model.provider)
        {
            candidates.push(model);
        }
    }
    // Rotate so the provider after `current` (by catalog position) leads.
    let current_position = available
        .iter()
        .position(|model| model.provider == current.provider);
    if let Some(position) = current_position {
        candidates.sort_by_key(|candidate| {
            let candidate_position = available
                .iter()
                .position(|model| model.provider == candidate.provider)
                .unwrap_or(usize::MAX);
            if candidate_position > position {
                candidate_position
            } else {
                candidate_position + available.len()
            }
        });
    }
    candidates.into_iter().cloned().collect()
}

/// Inputs to the startup-model lookup (TS `findInitialModel`).
#[derive(Clone, Copy)]
pub struct InitialModelOptions<'a> {
    pub cli_provider: Option<&'a str>,
    /// Explicit `--model` flag (a `provider/model` reference is inferred).
    pub cli_model: Option<&'a str>,
    /// Saved default provider (settings `defaultProvider`).
    pub default_provider: Option<&'a str>,
    /// Saved default model id (settings `defaultModel`).
    pub default_model_id: Option<&'a str>,
    /// The full catalog (custom + built-in, auth not filtered).
    pub all_models: &'a [Model],
    pub available_models: &'a [Model],
    /// The live-served models a credentialed fetch reached this process,
    /// in server order. Empty when only the static snapshot is known:
    /// a saved default missing from the catalog then survives on the
    /// provider template rather than 404ing against the endpoint.
    pub live_models: &'a [Model],
}

/// The startup model, in the TS priority order:
/// 1. CLI flags (`--provider` + `--model`, resolved against the full catalog;
///    an unresolved flagged model resolves to `None`, the caller's error)
/// 2. The saved settings default, rebuilt from the provider template when the
///    saved id is missing from the catalog
/// 3. The featured default (prime-inference INTELLECT-4, then per-provider ids)
/// 4. The first available model.
#[must_use]
pub fn find_initial_model(options: &InitialModelOptions<'_>) -> Option<Model> {
    if let (Some(provider), Some(pattern)) = (options.cli_provider, options.cli_model) {
        let resolved = resolve_cli_model(Some(provider), pattern, options.all_models);
        // A flagged model that cannot resolve fails the whole lookup; the
        // caller surfaces the error (TS exits the process at this point).
        return resolved.model;
    }
    if let (Some(provider), Some(id)) = (options.default_provider, options.default_model_id) {
        if let Some(found) = options
            .available_models
            .iter()
            .find(|model| model.provider == provider && model.id == id)
        {
            return Some(found.clone());
        }
        // The default the live endpoint does not serve: substitute the
        // first live-served model of the same provider rather than send
        // a request that will 404. A configured twin (endpoint and compat
        // overrides from the catalog) is preferred over the raw live entry,
        // which carries only the endpoint's own view of the model.
        // A private Prime Inference default that lost its entitlement is a
        // different failure: the team lost the route, not the endpoint the
        // model. It falls through to the normal chain (preferred default,
        // then first available) exactly like the template-rebuild skip
        // below, so the user lands on a model they configured rather than
        // an arbitrary live entry.
        if !is_private_prime_inference_reference(provider, id) {
            let provider_has_live = options
                .live_models
                .iter()
                .any(|model| model.provider == provider);
            if provider_has_live {
                if let Some(served) =
                    first_live_served_model(provider, options.live_models, options.available_models)
                {
                    return Some(served.clone());
                }
            } else if let Some(rebuilt) =
                build_fallback_model(provider, id, options.available_models)
            {
                return Some(rebuilt);
            }
        }
    }
    find_preferred_default_model(options.available_models, options.live_models)
        .or_else(|| first_fallback_model(options.available_models))
}

/// The substitute for a default the live catalog does not serve: the
/// configured twin in `available_models` of the first fallback-eligible model
/// of `provider` in server order, else the first fallback-eligible served one.
/// `claude-fable-*` is never chosen as an implicit substitute.
fn first_live_served_model<'a>(
    provider: &str,
    live_models: &'a [Model],
    available_models: &'a [Model],
) -> Option<&'a Model> {
    let served: Vec<&Model> = live_models
        .iter()
        .filter(|model| model.provider == provider && !is_excluded_fallback_model(model))
        .collect();
    served
        .iter()
        .copied()
        .find_map(|model| {
            available_models
                .iter()
                .find(|available| available.provider == model.provider && available.id == model.id)
        })
        .or_else(|| served.first().copied())
}

/// Startup model resolution: the initial-model chain (`find_initial_model`),
/// then the preferred default across `all_models` when no provider has auth
/// yet, then the first fallback-eligible model in `all_models`.
#[must_use]
pub fn find_startup_model(options: &InitialModelOptions<'_>) -> Option<Model> {
    find_initial_model(options)
        .or_else(|| find_preferred_default_model(options.all_models, options.live_models))
        .or_else(|| first_fallback_model(options.all_models))
}

/// The private-model predicate without a full `Model` value (TS
/// `isPrivatePrimeInferenceModel({ provider, id })`).
#[must_use]
fn is_private_prime_inference_reference(provider: &str, model_id: &str) -> bool {
    provider == "prime-inference"
        && super::prime_inference::is_private_prime_inference_model_id(model_id)
}

#[cfg(test)]
mod tests {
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
        let preferred = find_preferred_default_model(&available, &live)
            .expect("the anthropic default resolves");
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
        let mut private_vision =
            model("prime-inference", "internal/vision-route", "Vision Private");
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
}
