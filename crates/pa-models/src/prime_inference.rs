//! Prime Inference: the live, credentialed model catalog.
//!
//! `X-Prime-Team-ID` (when a team is configured) is what makes
//! private/internal models appear for entitled users.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use hmac::{Hmac, KeyInit, Mac};
use pa_types::ai::{
    CompatKind, Model, ModelCompat, ModelCost, ModelInput, ModelServing, ModelThinkingLevel,
    OpenAiCompletionsCompat, ThinkingFormat, ThinkingLevelMap,
};
use pa_types::JsNumber;
use serde::Deserialize;
use sha2::Sha256;

use crate::cache::{CatalogCache, RefreshOptions};
use crate::chain::PROVIDER_CATALOG_CACHE_FILE;
use crate::fetch::CatalogFetcher;
use crate::schema::{parse_model_catalog, InvalidEntries};
use crate::transports;

pub const PRIME_INFERENCE_BASE_URL: &str = "https://api.pinference.ai/api/v1";

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Conservative specs for a served gateway row that carries null specs and
/// has no compiled template: small enough that no request built against
/// them can overrun a real route, large enough that the model is usable.
const FALLBACK_CONTEXT_WINDOW: u64 = 131_072;
const FALLBACK_MAX_TOKENS: u64 = 32_768;

const CACHE_FILE: &str = "prime-inference-models-cache.json";

/// One entry of the Prime Inference `/models` response.
#[derive(Debug, Clone, Default)]
pub struct PrimeInferenceEntry {
    pub id: String,
    pub name: Option<String>,
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub vision: Option<bool>,
    pub reasoning: Option<bool>,
    /// Request parameter names the live route declares; absent when the
    /// route reports none.
    pub supported_parameters: Option<Vec<String>>,
    /// Reasoning effort values the live route declares; absent when the
    /// route has no effort selector.
    pub reasoning_efforts: Option<Vec<String>>,
    pub reasoning_mandatory: Option<bool>,
    /// How the route is served (the live `serving` field): `Some(Hosted)`
    /// on Prime's own clusters, `Some(Gateway)` through the Prime gateway;
    /// `None` when the route does not declare it.
    pub serving: Option<ModelServing>,
}

/// Reasoning request controls derived from a live Prime Inference catalog
/// entry. The gateway validates reasoning values per route and rejects
/// undeclared efforts, so only declared values are ever sent.
#[derive(Debug, Clone, PartialEq)]
pub struct PrimeInferenceReasoningControls {
    pub supports_reasoning_effort: bool,
    /// Thinking format required to address the route's declared reasoning
    /// parameters.
    pub thinking_format: Option<ThinkingFormat>,
    /// Local-to-route effort map; absent when the route exposes no reasoning
    /// parameter.
    pub thinking_level_map: Option<ThinkingLevelMap>,
}

const REASONING_EFFORT_LEVELS: [ModelThinkingLevel; 6] = [
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

/// Derive reasoning request controls from the parameters a live route declares. Returns `None`
/// when the route does not report parameter support; callers then keep their bundled template
/// compat.
#[must_use]
pub fn prime_inference_reasoning_controls(
    entry: &PrimeInferenceEntry,
) -> Option<PrimeInferenceReasoningControls> {
    let supported = entry.supported_parameters.as_ref()?;
    let includes = |parameter: &str| supported.iter().any(|p| p == parameter);
    let supports_reasoning_effort = includes("reasoning_effort");
    let mandatory = entry.reasoning_mandatory == Some(true);
    let mut thinking_level_map = None;
    if supports_reasoning_effort && entry.reasoning_efforts.is_some() {
        // Efforts are only addressable through reasoning_effort; without
        // that parameter the route falls through to the reasoning-object
        // toggle.
        let efforts = entry.reasoning_efforts.as_deref().unwrap_or_default();
        let mut map = ThinkingLevelMap::new();
        // Mandatory routes cannot disable reasoning; non-mandatory effort
        // routes accept "none" as the disable value even when they do not
        // list it.
        map.insert(
            ModelThinkingLevel::Off,
            (!mandatory).then(|| "none".to_string()),
        );
        for level in REASONING_EFFORT_LEVELS {
            map.insert(
                level,
                efforts
                    .contains(&level.wire_name().to_string())
                    .then(|| level.wire_name().to_string()),
            );
        }
        thinking_level_map = Some(map);
    } else if includes("reasoning") {
        // The route can only toggle reasoning on or off; expose a single
        // generic level.
        let mut map = ThinkingLevelMap::new();
        if mandatory {
            map.insert(ModelThinkingLevel::Off, None);
        }
        for level in [
            ModelThinkingLevel::Minimal,
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::Xhigh,
            ModelThinkingLevel::Max,
        ] {
            map.insert(level, None);
        }
        map.insert(ModelThinkingLevel::High, Some("high".to_string()));
        thinking_level_map = Some(map);
    }
    let thinking_format = if includes("enable_thinking") {
        Some(ThinkingFormat::Zai)
    } else if includes("reasoning") && !supports_reasoning_effort {
        Some(ThinkingFormat::Openrouter)
    } else {
        None
    };
    Some(PrimeInferenceReasoningControls {
        supports_reasoning_effort,
        thinking_format,
        thinking_level_map,
    })
}

#[derive(Debug, Clone)]
pub struct PrimeInferenceCredentials {
    pub api_key: String,
    pub team_id: Option<String>,
}

/// Private ids: `internal/*`, `dev/*`, or any id containing `:`.
#[must_use]
pub fn is_private_prime_inference_model_id(model_id: &str) -> bool {
    let normalized = model_id.to_ascii_lowercase();
    normalized.starts_with("internal/")
        || normalized.starts_with("dev/")
        || normalized.contains(':')
}

/// The scope key for a credential+team pair: HMAC-SHA256 of the team id over the api key with a
/// domain-separation prefix (`privatePrimeAuthorizationFingerprint`). The api key is the MAC key,
/// never a hashed password: the fingerprint stays stable for disk cache reuse without leaking it.
///
/// # Panics
///
/// Never for any input: `Hmac::<Sha256>::new_from_slice` accepts api keys of every length.
#[must_use]
pub fn scope_key(api_key: &str, team_id: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(api_key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"prime-agent:private-prime-authorization:v1\0");
    mac.update(team_id.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

#[derive(Debug, Deserialize)]
struct WireItem {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    pricing: WirePricing,
    #[serde(default)]
    specs: Option<WireSpecs>,
    /// The raw `supported_parameters` list: non-strings drop during
    /// sanitization, so a mixed array must not fail the whole item. Feeds
    /// the tool-capability filter and the reasoning controls.
    #[serde(default)]
    supported_parameters: Option<serde_json::Value>,
    /// The raw `reasoning` object (`supported_efforts`, `mandatory`).
    #[serde(default)]
    reasoning: Option<serde_json::Value>,
    /// The raw `serving` field (`hosted` or `gateway`): any other value
    /// drops to `None` instead of failing the item, so a future value
    /// never hides the model.
    #[serde(default)]
    serving: Option<serde_json::Value>,
}

// Wire contract: the field names mirror the Prime Inference `/models`
// pricing keys (`*_usd_per_mtok`), so the shared postfix is not renamable.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Default, Deserialize)]
struct WirePricing {
    #[serde(default)]
    input_usd_per_mtok: Option<f64>,
    #[serde(default)]
    output_usd_per_mtok: Option<f64>,
    #[serde(default)]
    cache_read_usd_per_mtok: Option<f64>,
    #[serde(default)]
    cache_write_usd_per_mtok: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct WireSpecs {
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    supports_reasoning: Option<bool>,
    #[serde(default)]
    modalities: WireModalities,
}

#[derive(Debug, Default, Deserialize)]
struct WireModalities {
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    output: Vec<String>,
}

fn positive_integer(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

/// A non-empty, de-duplicated list of non-empty strings: absent or
/// empty input is `None`, non-strings drop silently.
fn parse_string_array(value: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    let mut entries: Vec<String> = Vec::with_capacity(items.len());
    // Membership goes through a HashSet (a hostile-but-valid item with tens
    // of thousands of unique strings must not turn the synchronous refresh
    // parse quadratic); `entries` keeps the first-occurrence order.
    let mut seen: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(items.len());
    for item in items {
        if let Some(text) = item.as_str() {
            if !text.is_empty() && seen.insert(text) {
                entries.push(text.to_string());
            }
        }
    }
    (!entries.is_empty()).then_some(entries)
}

/// Parse the Prime Inference `/models` payload.
///
/// # Errors
///
/// Fails when the payload carries no `data` array, on a duplicate model
/// id, or when every entry was dropped and `allow_empty` is false.
// TS-parity parser: entry sanitization stays one pass over each item.
#[allow(clippy::too_many_lines)]
pub fn parse_prime_inference_model_catalog(
    value: &serde_json::Value,
    allow_empty: bool,
) -> Result<Vec<PrimeInferenceEntry>, String> {
    let Some(items) = value.get("data").and_then(serde_json::Value::as_array) else {
        return Err("Invalid Prime Inference model catalog".into());
    };
    let mut entries = Vec::with_capacity(items.len());
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for item in items {
        let Ok(wire) = serde_json::from_value::<WireItem>(item.clone()) else {
            continue;
        };
        if wire.id.is_empty() || wire.id.chars().count() > 1_024 {
            continue;
        }
        if wire
            .id
            .chars()
            .any(|c| (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)))
        {
            continue;
        }
        let Some(input) = wire
            .pricing
            .input_usd_per_mtok
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        let Some(output) = wire
            .pricing
            .output_usd_per_mtok
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        if !seen.insert(wire.id.clone()) {
            return Err(format!("Duplicate Prime Inference model {}", wire.id));
        }
        let supported_parameters = parse_string_array(wire.supported_parameters.as_ref());
        // Capability filtering (a documented deviation from the TS parser, which never reads this
        // field): a route declaring its supported parameters without "tools" can never serve a
        // session (the router answers `404 No endpoints found that support tool use`); entries
        // without the field stay.
        if supported_parameters
            .as_ref()
            .is_some_and(|parameters| !parameters.iter().any(|parameter| parameter == "tools"))
        {
            continue;
        }
        let name = wire
            .display_name
            .map(|name| {
                name.chars()
                    .filter(|c| (*c as u32) > 0x1f && !(0x7f..=0x9f).contains(&(*c as u32)))
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .filter(|name| !name.is_empty());
        // A `null` specs object parses as absent: the entry keeps no live
        // shape and `build_prime_inference_models` falls back to the
        // compiled template (the gateway rows the live catalog ships
        // without specs).
        let specs = wire.specs.as_ref().filter(|specs| {
            specs.context_window.is_some()
                && specs.max_output_tokens.is_some()
                && specs.supports_reasoning.is_some()
                && !specs.modalities.input.is_empty()
                && !specs.modalities.output.is_empty()
        });
        let reasoning_spec = wire
            .reasoning
            .as_ref()
            .and_then(serde_json::Value::as_object);
        let reasoning_efforts =
            reasoning_spec.and_then(|spec| parse_string_array(spec.get("supported_efforts")));
        let reasoning_mandatory = reasoning_spec
            .and_then(|spec| spec.get("mandatory"))
            .and_then(serde_json::Value::as_bool)
            .filter(|mandatory| *mandatory);
        let serving = wire
            .serving
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .and_then(|serving| match serving {
                "hosted" => Some(ModelServing::Hosted),
                "gateway" => Some(ModelServing::Gateway),
                _ => None,
            });
        let mut entry = PrimeInferenceEntry {
            id: wire.id,
            name,
            input,
            output,
            serving,
            cache_read: wire
                .pricing
                .cache_read_usd_per_mtok
                .filter(|v| v.is_finite() && *v >= 0.0),
            cache_write: wire
                .pricing
                .cache_write_usd_per_mtok
                .filter(|v| v.is_finite() && *v >= 0.0),
            supported_parameters,
            reasoning_efforts,
            reasoning_mandatory,
            ..PrimeInferenceEntry::default()
        };
        if let Some(specs) = specs {
            let context_window = positive_integer(specs.context_window).unwrap_or_default();
            let max_tokens = positive_integer(specs.max_output_tokens)
                .map(|max| max.min(context_window))
                .unwrap_or_default();
            entry.context_window = Some(context_window);
            entry.max_tokens = Some(max_tokens);
            entry.vision = Some(specs.modalities.input.iter().any(|m| m == "image"));
            entry.reasoning = specs.supports_reasoning;
        }
        entries.push(entry);
    }
    if entries.is_empty() && !allow_empty {
        return Err("Prime Inference model catalog is empty".into());
    }
    Ok(entries)
}

/// The specs a live row can adopt from the provider catalog: display
/// name, context window, output limit, input modalities, and reasoning
/// flag of one non-prime-inference model in the chain's provider catalog
/// cache. `thinking_level_map` is excluded because undeclared routes use
/// `default_compat()` (`supports_reasoning_effort: Some(false)`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CrossSpecs {
    name: String,
    context_window: u64,
    max_tokens: u64,
    input: Vec<ModelInput>,
    reasoning: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedCrossSpecs<'a> {
    specs: &'a CrossSpecs,
    adopt_name: bool,
}

/// The provider-catalog cross index: a live row with missing metadata and no
/// compiled template adopts `context_window`, `max_tokens`, input modalities,
/// and `reasoning` (and `name` for native provider matches) from the provider
/// catalog's model for the same id before falling back to conservative
/// defaults. Every non-prime-inference model is indexed under two lowercase
/// keys: `provider/id` (a Prime Inference row id is `provider/model`) and its
/// full id.
#[derive(Debug, Default)]
pub struct CrossSpecIndex {
    by_provider_id: HashMap<String, CrossSpecs>,
    by_id: HashMap<String, CrossSpecs>,
}

impl CrossSpecIndex {
    /// Index every non-prime-inference model (Prime Inference itself is
    /// fetched live with credentials). The first entry wins a shared key:
    /// the schema rejects duplicate `(provider, id)` pairs, but different
    /// providers can list the same id.
    #[must_use]
    pub fn from_provider_models(models: impl IntoIterator<Item = Model>) -> Self {
        let mut index = CrossSpecIndex::default();
        for model in models {
            if model.provider == "prime-inference" {
                continue;
            }
            let specs = CrossSpecs {
                name: model.name,
                context_window: model.context_window,
                max_tokens: model.max_tokens,
                input: model.input,
                reasoning: model.reasoning,
            };
            index
                .by_provider_id
                .entry(format!("{}/{}", model.provider, model.id).to_ascii_lowercase())
                .or_insert_with(|| specs.clone());
            index
                .by_id
                .entry(model.id.to_ascii_lowercase())
                .or_insert(specs);
        }
        index
    }

    /// Resolve a live row id, in order: an exact native `(provider, id)`
    /// match as `provider/id`, a native `(provider, id)` match with dots in
    /// the model portion normalized to dashes, then an aggregator catalog
    /// model whose full id matches. Only native matches adopt display names
    /// because aggregators prefix names with the vendor.
    fn resolve(&self, id: &str) -> Option<ResolvedCrossSpecs<'_>> {
        let id = id.to_ascii_lowercase();
        if let Some(specs) = self.by_provider_id.get(&id) {
            return Some(ResolvedCrossSpecs {
                specs,
                adopt_name: true,
            });
        }
        if let Some((provider, model)) = id.split_once('/').filter(|(_, model)| model.contains('.'))
        {
            let dashed = model.replace('.', "-");
            if let Some(specs) = self.by_provider_id.get(&format!("{provider}/{dashed}")) {
                return Some(ResolvedCrossSpecs {
                    specs,
                    adopt_name: true,
                });
            }
        }
        self.by_id.get(&id).map(|specs| ResolvedCrossSpecs {
            specs,
            adopt_name: false,
        })
    }
}

/// The disk form of the provider catalog cache: `{url, scope, fetchedAt,
/// etag?, payload}`, where the payload is the provider catalog response
/// the chain validated when it stored the snapshot.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderSnapshotFile {
    payload: serde_json::Value,
}

/// Load the cross index from the chain's provider catalog cache file. A
/// missing file, an unreadable snapshot, or a payload this build cannot
/// parse means an empty index: live rows then keep the conservative
/// defaults.
fn load_cross_spec_index(path: Option<&Path>) -> CrossSpecIndex {
    let models = path
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<ProviderSnapshotFile>(&bytes).ok())
        .and_then(|snapshot| {
            parse_model_catalog(&snapshot.payload, InvalidEntries::SkipInvalid).ok()
        })
        .map(|catalog| catalog.models);
    models.map_or_else(
        CrossSpecIndex::default,
        CrossSpecIndex::from_provider_models,
    )
}

#[derive(Debug, Default)]
struct CrossSpecCache {
    stamp: Option<(SystemTime, u64)>,
    generation: u64,
    index: Arc<CrossSpecIndex>,
}

/// The cross index for one catalog instance, loaded from the provider
/// cache file and reloaded when that snapshot appears, changes, or is
/// removed (keyed by mtime and byte length). Unchanged snapshots keep
/// the cached parse; every reload increments `generation` so cached
/// Prime Inference snapshots reparse against the updated catalog.
#[derive(Debug, Default)]
struct LazyCrossSpecIndex {
    path: Option<PathBuf>,
    cache: std::sync::Mutex<CrossSpecCache>,
}

impl LazyCrossSpecIndex {
    fn new(provider_catalog_path: Option<PathBuf>) -> Self {
        Self {
            path: provider_catalog_path,
            cache: std::sync::Mutex::new(CrossSpecCache::default()),
        }
    }

    fn current(&self) -> (u64, Arc<CrossSpecIndex>) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stamp = self.path.as_deref().and_then(|path| {
            let metadata = std::fs::metadata(path).ok()?;
            let modified = metadata.modified().ok()?;
            Some((modified, metadata.len()))
        });
        if cache.stamp == stamp {
            return (cache.generation, Arc::clone(&cache.index));
        }
        let index = match stamp {
            Some(_) => Arc::new(load_cross_spec_index(self.path.as_deref())),
            None => Arc::new(CrossSpecIndex::default()),
        };
        cache.stamp = stamp;
        cache.generation += 1;
        cache.index = Arc::clone(&index);
        (cache.generation, index)
    }

    fn current_generation(&self) -> u64 {
        self.current().0
    }

    #[cfg(test)]
    fn get(&self) -> Arc<CrossSpecIndex> {
        self.current().1
    }
}

/// The compiled-template default compat for live entries: routes that do
/// not describe their reasoning controls get no unconfirmed
/// `reasoning_effort` parameter (live `supported_parameters` drive the
/// override in [`build_prime_inference_models`]).
fn default_compat() -> ModelCompat {
    ModelCompat::from_kind(CompatKind::OpenAiCompletions(Box::new(
        OpenAiCompletionsCompat {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            max_tokens_field: Some(pa_types::ai::MaxTokensField::MaxTokens),
            supports_strict_mode: Some(false),
            ..OpenAiCompletionsCompat::default()
        },
    )))
}

/// Build the live model list from fetched entries against the compiled
/// templates. `None` means the coverage gate rejected the result. Rows
/// with missing specs and no compiled template adopt the provider catalog's
/// specs from `cross_specs` before the conservative defaults.
///
/// # Panics
///
/// Panics if a `ThinkingFormat` fails to serialize into JSON (unreachable: a plain string enum).
// Entry merge/coverage is one pass over the bundled templates.
#[allow(clippy::too_many_lines)]
pub fn build_prime_inference_models(
    bundled: &[Model],
    entries: &[PrimeInferenceEntry],
    include_private: bool,
    minimum_models: Option<usize>,
    cross_specs: &CrossSpecIndex,
) -> Option<Vec<Model>> {
    let templates: std::collections::HashMap<String, &Model> = bundled
        .iter()
        .map(|model| (model.id.to_ascii_lowercase(), model))
        .collect();
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        if !include_private && is_private_prime_inference_model_id(&entry.id) {
            continue;
        }
        let template = templates.get(&entry.id.to_ascii_lowercase()).copied();
        // A served row is never dropped for missing metadata. When the
        // endpoint omits display_name or specs and no compiled template
        // exists yet (a model newer than this build), the row first fills
        // missing fields from the provider catalog's specs for the same
        // model id; a row with no match anywhere builds with conservative
        // defaults: a 128K window keeps the route usable without risking
        // oversized requests.
        let needs_cross =
            template.is_none() && (entry.name.is_none() || entry.context_window.is_none());
        let cross = needs_cross
            .then(|| cross_specs.resolve(&entry.id))
            .flatten();
        let context_window = entry
            .context_window
            .or_else(|| template.map(|t| t.context_window))
            .or_else(|| cross.map(|resolved| resolved.specs.context_window))
            .unwrap_or(FALLBACK_CONTEXT_WINDOW);
        let max_tokens = entry
            .max_tokens
            .or_else(|| template.map(|t| t.max_tokens))
            .or_else(|| cross.map(|resolved| resolved.specs.max_tokens))
            .unwrap_or(FALLBACK_MAX_TOKENS)
            .min(context_window);
        let anthropic = entry.id.to_ascii_lowercase().starts_with("anthropic/");
        let mut compat = template
            .and_then(|t| t.compat.clone())
            .unwrap_or_else(default_compat);
        if anthropic {
            let mut raw = compat.raw.clone();
            raw.insert("cacheControlFormat".into(), serde_json::json!("anthropic"));
            compat = ModelCompat { raw };
        }
        let controls = prime_inference_reasoning_controls(entry);
        if let Some(controls) = &controls {
            // The live catalog is authoritative for which reasoning
            // parameters the route accepts; never emit one it does not
            // declare.
            compat.raw.insert(
                "supportsReasoningEffort".into(),
                serde_json::json!(controls.supports_reasoning_effort),
            );
            match controls.thinking_format {
                Some(format) => {
                    compat.raw.insert(
                        "thinkingFormat".into(),
                        serde_json::to_value(format).expect("thinking format serializes"),
                    );
                }
                None => {
                    compat.raw.remove("thinkingFormat");
                }
            }
        }
        // Live declarations rebuild the thinking levels; routes without
        // declarations keep only a compiled template's map (never
        // `cross_specs`, because undeclared gateway rows use
        // `default_compat()` with `supports_reasoning_effort: Some(false)`).
        let thinking_level_map = match &controls {
            Some(controls) => controls.thinking_level_map.clone(),
            None => template.and_then(|t| t.thinking_level_map.clone()),
        };
        let cache_read = entry.cache_read.or_else(|| {
            template.map(|t| t.cost.cache_read.as_f64()).or({
                if anthropic {
                    Some(entry.input * 0.1)
                } else {
                    Some(0.0)
                }
            })
        });
        let cache_write = entry.cache_write.or_else(|| {
            template.map(|t| t.cost.cache_write.as_f64()).or({
                if anthropic {
                    Some(entry.input * 1.25)
                } else {
                    Some(0.0)
                }
            })
        });
        let vision = entry
            .vision
            .or_else(|| {
                template.map(|t| t.input.iter().any(|mode| matches!(mode, ModelInput::Image)))
            })
            .or_else(|| {
                cross.map(|resolved| {
                    resolved
                        .specs
                        .input
                        .iter()
                        .any(|mode| matches!(mode, ModelInput::Image))
                })
            })
            .unwrap_or(false);
        models.push(Model {
            id: entry.id.clone(),
            name: entry
                .name
                .clone()
                .or_else(|| template.map(|t| t.name.clone()))
                .or_else(|| {
                    cross
                        .filter(|resolved| resolved.adopt_name)
                        .map(|resolved| resolved.specs.name.trim())
                        .filter(|name| !name.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| entry.id.clone()),
            api: "openai-completions".into(),
            provider: "prime-inference".into(),
            base_url: PRIME_INFERENCE_BASE_URL.into(),
            reasoning: entry
                .reasoning
                .or_else(|| template.map(|t| t.reasoning))
                .or_else(|| cross.map(|resolved| resolved.specs.reasoning))
                .unwrap_or_default(),
            thinking_level_map,
            input: if vision {
                vec![ModelInput::Text, ModelInput::Image]
            } else {
                vec![ModelInput::Text]
            },
            cost: ModelCost {
                input: JsNumber::from(entry.input),
                output: JsNumber::from(entry.output),
                cache_read: JsNumber::from(cache_read.unwrap_or_default()),
                cache_write: JsNumber::from(cache_write.unwrap_or_default()),
            },
            context_window,
            max_tokens,
            // Catalog chain models (the live Prime Inference snapshot)
            // stay capped: only explicit configuration flips the flag.
            max_tokens_explicit: false,
            featured: template.and_then(|t| t.featured),
            serving: entry.serving,
            headers: None,
            compat: Some(compat),
        });
    }
    // An explicit minimum stays authoritative, including the ungated `Some(0)`.
    if let Some(minimum) = minimum_models {
        return (models.len() >= minimum).then_some(models);
    }
    // Otherwise any structurally valid roster carrying at least one public
    // served model builds: a valid smaller account view (e.g. 5 or 50 models)
    // or a roster of newly served models with zero overlap against the compiled
    // snapshot must never be rejected just because the compiled table is
    // larger. Empty, missing-`data`, duplicate-id, and all-malformed payloads
    // are rejected upstream by `parse_prime_inference_model_catalog`, while a
    // private-only response (zero public models) is rejected here so it cannot
    // wipe the scope's public routes.
    models
        .iter()
        .any(|model| !is_private_prime_inference_model_id(&model.id))
        .then_some(models)
}

/// Replace the base list's prime-inference section with the live models.
#[must_use]
pub fn merge_prime_inference_models(bundled: &[Model], live: Option<&[Model]>) -> Vec<Model> {
    match live {
        None => bundled.to_vec(),
        Some(live) => {
            let mut merged: Vec<Model> = bundled
                .iter()
                .filter(|model| model.provider != "prime-inference")
                .cloned()
                .collect();
            merged.extend(live.iter().cloned());
            merged
        }
    }
}

#[derive(Clone)]
struct ParsedSnapshot {
    cross_spec_generation: u64,
    models: Arc<Vec<Model>>,
}

/// The scope-keyed Prime Inference catalog: one last-good snapshot per
/// credential+team scope, fetched live with credentials. The snapshot keeps
/// the scope's private routes, so it is the private-model authorization. Empty,
/// malformed, or private-only responses keep the last-good snapshot instead of
/// wiping the public routes.
pub struct PrimeInferenceCatalog {
    cache: CatalogCache<ParsedSnapshot>,
    cross_specs: Arc<LazyCrossSpecIndex>,
    reparse_lock: std::sync::Mutex<()>,
}

impl PrimeInferenceCatalog {
    /// A catalog persisted beside `models_dir`, using the compiled entries
    /// as templates.
    #[must_use]
    pub fn new(models_dir: Option<PathBuf>) -> Self {
        Self::with_base_url(models_dir, PRIME_INFERENCE_BASE_URL)
    }

    /// [`PrimeInferenceCatalog::new`] with an explicit API base URL (test
    /// seam for running the credentialed flow against a local server).
    #[must_use]
    pub fn with_base_url(models_dir: Option<PathBuf>, base_url: &str) -> Self {
        let templates = Arc::new(transports::prime_inference_offline_entries());
        let cache_path = models_dir.as_ref().map(|dir| dir.join(CACHE_FILE));
        let cross_specs = Arc::new(LazyCrossSpecIndex::new(
            models_dir.map(|dir| dir.join(PROVIDER_CATALOG_CACHE_FILE)),
        ));
        let parse_templates = Arc::clone(&templates);
        let parse_cross_specs = Arc::clone(&cross_specs);
        let parse: crate::cache::CatalogParse<ParsedSnapshot> = Arc::new(move |payload, _scope| {
            let entries = parse_prime_inference_model_catalog(payload, false)?;
            let (cross_spec_generation, cross) = parse_cross_specs.current();
            let models =
                build_prime_inference_models(&parse_templates, &entries, true, None, &cross)
                    .ok_or_else(|| "Prime Inference catalog coverage gate failed".to_string())?;
            Ok(ParsedSnapshot {
                cross_spec_generation,
                models: Arc::new(models),
            })
        });
        Self {
            cache: CatalogCache::new(
                &format!("{base_url}/models"),
                cache_path,
                Arc::new(CatalogFetcher::with_limits(
                    crate::fetch::FETCH_TIMEOUT,
                    MAX_RESPONSE_BYTES,
                )),
                parse,
            ),
            cross_specs,
            reparse_lock: std::sync::Mutex::new(()),
        }
    }

    pub fn scope_for(&self, credentials: &PrimeInferenceCredentials) -> String {
        scope_key(
            &credentials.api_key,
            credentials.team_id.as_deref().unwrap_or_default(),
        )
    }

    /// The scope recorded in the stored disk snapshot, when one exists (the
    /// auth-scope observation's first-request seed; a login or logout that
    /// predates the process is still detected).
    pub fn stored_scope(&self) -> Option<String> {
        self.cache.stored_scope()
    }

    /// Reparse the cached snapshot when the provider-catalog cross index has
    /// advanced past the generation that built `snapshot`, retrying a bounded
    /// number of times if a concurrent snapshot write supersedes the CAS.
    fn ensure_current_cross_specs(
        &self,
        scope: &str,
        snapshot: &ParsedSnapshot,
    ) -> Option<Vec<Model>> {
        if snapshot.cross_spec_generation == self.cross_specs.current_generation() {
            return Some(snapshot.models.as_ref().clone());
        }
        let _guard = self
            .reparse_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for _ in 0..3 {
            let generation = self.cross_specs.current_generation();
            let current = self.cache.get(scope)?;
            if current.cross_spec_generation == generation {
                return Some(current.models.as_ref().clone());
            }
            self.cache.reparse();
        }
        self.cache
            .get(scope)
            .map(|updated| updated.models.as_ref().clone())
    }

    /// The last-good snapshot for a scope, or None (callers fall back to the
    /// compiled offline entries).
    pub fn get(&self, credentials: &PrimeInferenceCredentials) -> Option<Vec<Model>> {
        let scope = self.scope_for(credentials);
        let snapshot = self.cache.get(&scope)?;
        self.ensure_current_cross_specs(&scope, &snapshot)
    }

    /// Clear one scope's cache (revocation, logout).
    pub fn clear(&self, credentials: &PrimeInferenceCredentials) {
        self.cache.clear(&self.scope_for(credentials));
    }

    /// Live credentialed refresh: coalesced, hourly gated, scope-isolated;
    /// 401/403 clears only this scope. Never blocks on errors.
    pub async fn refresh(
        &self,
        credentials: &PrimeInferenceCredentials,
        force: bool,
    ) -> Option<Vec<Model>> {
        self.refresh_with_status(credentials, force).await.value
    }

    /// [`PrimeInferenceCatalog::refresh`] returning both the served snapshot
    /// and any non-fatal network/parse error (last-good retained on error,
    /// except 401/403 revocation).
    pub async fn refresh_with_status(
        &self,
        credentials: &PrimeInferenceCredentials,
        force: bool,
    ) -> crate::cache::RefreshResult<Vec<Model>> {
        let mut headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {}", credentials.api_key),
        )];
        if let Some(team_id) = &credentials.team_id {
            headers.push(("X-Prime-Team-ID".to_string(), team_id.clone()));
        }
        let scope = self.scope_for(credentials);
        let result = self
            .cache
            .refresh_with_status(
                &scope,
                RefreshOptions {
                    force,
                    headers,
                    is_current: None,
                },
            )
            .await;
        crate::cache::RefreshResult {
            value: result
                .value
                .and_then(|snapshot| self.ensure_current_cross_specs(&scope, &snapshot)),
            error: result.error,
            cache_cleared: result.cache_cleared,
        }
    }
}

#[cfg(test)]
mod tests;
