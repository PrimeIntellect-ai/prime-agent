//! The no-cold-start chain and refresh cadence.
//! Disk cache -> bundled snapshot -> compiled fallback: a user always has
//! models, offline or not. Resolution returns fresh snapshots: a
//! mid-session refresh never retargets the active model.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use crate::bundled::{load_bundled_models, BundledAssets};
use crate::cache::{CatalogCache, OriginCatalogParse, ParseOrigin, RefreshOptions, PUBLIC_SCOPE};
use crate::fetch::{CatalogFetcher, MODEL_CATALOG_URL};
use crate::pinning::{parse_provider_model_catalog_with_report, PinnedTemplates};
use crate::prime_inference::{
    merge_prime_inference_models, PrimeInferenceCatalog, PrimeInferenceCredentials,
    PRIME_INFERENCE_BASE_URL,
};
use crate::transports;
use crate::Model;

/// The provider-model-catalog cache file, beside models.json.
pub const PROVIDER_CATALOG_CACHE_FILE: &str = "provider-model-catalog.v1.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshTrigger {
    /// Process startup (background, non-blocking, forced).
    Startup,
    /// The hourly timer (interval-gated).
    Hourly,
    /// The model/plugin picker opened (interval-gated).
    PickerOpen,
    /// Auth changed (forced — the account's view may be different).
    AuthChange,
    /// Explicit `/reload` (forced — bypasses the hourly gating window).
    Reload,
}

impl RefreshTrigger {
    /// Forced triggers skip the hourly gating window.
    #[must_use]
    pub fn forced(self) -> bool {
        matches!(
            self,
            RefreshTrigger::Startup | RefreshTrigger::AuthChange | RefreshTrigger::Reload
        )
    }
}

/// Outcome of an awaited catalog refresh across the provider and Prime Inference layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogRefreshReport {
    /// Non-`None` when the provider model catalog refresh failed.
    pub provider_error: Option<String>,
    /// True when the provider refresh failed but a cached snapshot remained available.
    pub provider_kept_cache: bool,
    /// Non-`None` when the credentialed Prime Inference catalog refresh failed.
    pub prime_inference_error: Option<String>,
    /// True when the Prime Inference refresh failed but a cached snapshot remained available.
    pub prime_inference_kept_cache: bool,
    /// True when HTTP 401/403 cleared an existing credential-scoped Prime Inference cache.
    pub prime_inference_cache_cleared: bool,
}

impl CatalogRefreshReport {
    /// Whether every attempted catalog refresh succeeded.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.provider_error.is_none() && self.prime_inference_error.is_none()
    }

    /// Clean non-fatal user-facing note when one or both fetches failed, or `None` on full success.
    #[must_use]
    pub fn warning_note(&self) -> Option<String> {
        match (&self.provider_error, &self.prime_inference_error) {
            (None, None) => None,
            (Some(_), None) => {
                if self.provider_kept_cache {
                    Some("provider model catalog refresh failed; kept cached catalog".to_string())
                } else {
                    Some(
                        "provider model catalog refresh failed; no cached catalog available"
                            .to_string(),
                    )
                }
            }
            (None, Some(_)) => {
                if self.prime_inference_cache_cleared {
                    Some(
                        "Prime Inference model catalog refresh failed; cleared cached Prime Inference catalog"
                            .to_string(),
                    )
                } else if self.prime_inference_kept_cache {
                    Some(
                        "Prime Inference model catalog refresh failed; kept cached catalog"
                            .to_string(),
                    )
                } else {
                    Some(
                        "Prime Inference model catalog refresh failed; no cached catalog available"
                            .to_string(),
                    )
                }
            }
            (Some(_), Some(_)) => {
                if self.provider_kept_cache
                    && self.prime_inference_kept_cache
                    && !self.prime_inference_cache_cleared
                {
                    Some(
                        "model catalog refresh failed (offline or unreachable); kept cached catalog"
                            .to_string(),
                    )
                } else if !self.provider_kept_cache
                    && !self.prime_inference_kept_cache
                    && !self.prime_inference_cache_cleared
                {
                    Some(
                        "model catalog refresh failed (offline or unreachable); no cached catalog available"
                            .to_string(),
                    )
                } else {
                    let provider_outcome = if self.provider_kept_cache {
                        "kept cached provider catalog"
                    } else {
                        "no cached provider catalog available"
                    };
                    let pi_outcome = if self.prime_inference_cache_cleared {
                        "cleared cached Prime Inference catalog"
                    } else if self.prime_inference_kept_cache {
                        "kept cached Prime Inference catalog"
                    } else {
                        "no cached Prime Inference catalog available"
                    };
                    Some(format!(
                        "model catalog refresh failed; {provider_outcome}, {pi_outcome}"
                    ))
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PrimeCredentials {
    pub api_key: String,
    pub team_id: Option<String>,
}

impl PrimeCredentials {
    fn as_inference(&self) -> PrimeInferenceCredentials {
        PrimeInferenceCredentials {
            api_key: self.api_key.clone(),
            team_id: self.team_id.clone(),
        }
    }
}

type CatalogWarningSink = Arc<dyn Fn(&str) + Send + Sync>;

/// The catalog subsystem facade: no-cold-start resolution + refresh.
pub struct ModelCatalog {
    provider_cache: CatalogCache<Vec<Model>>,
    prime_inference: PrimeInferenceCatalog,
    bundled: BundledAssets,
    templates: PinnedTemplates,
    compiled: Arc<Vec<Model>>,
    /// Optional sink for one-line fresh-fetch warnings (the supervisor routes
    /// these into the rotating daemon log because detached supervisors discard
    /// stderr).
    warning_sink: Arc<Mutex<Option<CatalogWarningSink>>>,
    /// Guards [`ModelCatalog::spawn_hourly_refresh`]: one loop per instance.
    hourly_loop: OnceLock<()>,
    /// The Prime Inference credential scope the last catalog request in this process observed:
    /// `None` until the first observation (the disk snapshot's stored scope seeds it, so a login or
    /// logout that predates this process's first request is still detected), then the live scope
    /// (`Some(None)` = no credentials). Both levels carry meaning (the documented three states), so
    /// nesting is the contract, not an accidental Option<Option>.
    #[allow(clippy::option_option)]
    pi_scope_seen: Mutex<Option<Option<String>>>,
}

impl ModelCatalog {
    /// The production catalog: caches beside `models_dir` (None = in-memory
    /// registry use), bundled assets at the package root.
    #[must_use]
    pub fn new(models_dir: Option<PathBuf>) -> Self {
        Self::with_urls(
            models_dir,
            None,
            MODEL_CATALOG_URL,
            PRIME_INFERENCE_BASE_URL,
        )
    }

    /// [`ModelCatalog::new`] with an explicit bundled-asset directory
    /// (tests, staged installs).
    #[must_use]
    pub fn with_bundled_dir(models_dir: Option<PathBuf>, bundled_dir: Option<PathBuf>) -> Self {
        Self::with_urls(
            models_dir,
            bundled_dir,
            MODEL_CATALOG_URL,
            PRIME_INFERENCE_BASE_URL,
        )
    }

    /// [`ModelCatalog::new`] with both remote URLs overridden (hermetic
    /// tests run the two fetch layers against a local server).
    pub fn with_urls(
        models_dir: Option<PathBuf>,
        bundled_dir: Option<PathBuf>,
        model_catalog_url: &str,
        pi_base_url: &str,
    ) -> Self {
        let templates = PinnedTemplates::from_compiled();
        let compiled = Arc::new(transports::compiled_models().to_vec());
        let pin_templates = templates.clone();
        let warning_sink: Arc<Mutex<Option<CatalogWarningSink>>> = Arc::new(Mutex::new(None));
        let parse_sink = Arc::clone(&warning_sink);
        let parse: OriginCatalogParse<Vec<Model>> = Arc::new(move |payload, _scope, origin| {
            let (result, skipped) =
                parse_provider_model_catalog_with_report(payload, &pin_templates);
            if origin == ParseOrigin::FreshFetch {
                if let Some(report) = skipped {
                    let line = report.log_line();
                    let sink = parse_sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(sink) = sink {
                        sink(&line);
                    } else {
                        // Callers without an installed log sink (workers, whose stderr goes to
                        // worker-<id>.stderr.log, or CLI commands) fall back to stderr.
                        eprintln!("{line}");
                    }
                }
            }
            result
        });
        let cache_path = models_dir
            .as_ref()
            .map(|dir| dir.join(PROVIDER_CATALOG_CACHE_FILE));
        Self {
            provider_cache: CatalogCache::with_origin_parse(
                model_catalog_url,
                cache_path,
                Arc::new(CatalogFetcher::new()),
                parse,
            ),
            prime_inference: PrimeInferenceCatalog::with_base_url(models_dir, pi_base_url),
            bundled: bundled_dir
                .map_or_else(BundledAssets::at_package_root, BundledAssets::from_dir),
            templates,
            compiled,
            warning_sink,
            hourly_loop: OnceLock::new(),
            pi_scope_seen: Mutex::new(None),
        }
    }

    /// Install a sink receiving one-line warnings emitted on fresh catalog
    /// fetches (the supervisor uses this to append to its rotating daemon log).
    pub fn set_warning_sink(&self, sink: impl Fn(&str) + Send + Sync + 'static) {
        *self
            .warning_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(sink));
    }

    /// Whether the live Prime Inference credential scope changed since the last catalog request
    /// this process served — the split-process port of TS `authStorage.onChange`: the stored disk
    /// scope only seeds the first observation; afterwards only live credentials are trusted. Every
    /// call records the current scope as the next comparison base.
    ///
    /// # Panics
    ///
    /// Panics if the scope-observation mutex is poisoned.
    pub fn credentials_changed(&self, credentials: Option<&PrimeCredentials>) -> bool {
        let current = credentials
            .map(|credentials| self.prime_inference.scope_for(&credentials.as_inference()));
        let mut seen = self.pi_scope_seen.lock().expect("scope observation lock");
        let last = seen
            .clone()
            .unwrap_or_else(|| self.prime_inference.stored_scope());
        *seen = Some(current.clone());
        last != current
    }

    /// Resolve the current catalog through the no-cold-start chain, merging
    /// the live Prime Inference snapshot for `credentials` when given.
    /// Never fails; never blocks on the network.
    pub fn resolve(&self, credentials: Option<&PrimeCredentials>) -> Vec<Model> {
        let base = match self.provider_cache.get(PUBLIC_SCOPE) {
            Some(remote) => {
                // Step 1: validated last-good cache + the compiled offline
                // Prime Inference entries (private/live entries come from
                // the credentialed snapshot below).
                let mut models = remote;
                for model in transports::prime_inference_offline_entries() {
                    models.push(model);
                }
                models
            }
            // Step 2: packaged bundled snapshot (damaged assets are None).
            None => match self
                .bundled
                .read_models()
                .and_then(|asset| load_bundled_models(&asset, &self.templates))
            {
                Some(bundled) => bundled,
                // Step 3: compiled fallback.
                None => self.compiled.as_ref().clone(),
            },
        };
        let live = credentials
            .and_then(|credentials| self.prime_inference.get(&credentials.as_inference()));
        match live {
            Some(live) => merge_prime_inference_models(&base, Some(&live)),
            None => base,
        }
    }

    /// The live Prime Inference snapshot for these credentials, or `None`
    /// when no credentialed fetch has landed. The startup chain's live
    /// fallback uses this to stay empty rather than substituting compiled
    /// entries: `resolve(None)` returns the compiled table, not the live
    /// one, so it must never feed the "live models" surface.
    pub fn live_prime_inference_snapshot(
        &self,
        credentials: &PrimeCredentials,
    ) -> Option<Vec<Model>> {
        self.prime_inference.get(&credentials.as_inference())
    }

    /// Fire-and-forget refresh for `trigger`; errors are caught and last-good
    /// retained, never surfaced into a session.
    pub fn trigger_refresh(self: &Arc<Self>, trigger: RefreshTrigger) {
        self.trigger_refresh_with_credentials(trigger, None);
    }

    /// [`ModelCatalog::trigger_refresh`] plus a credentialed Prime Inference
    /// refresh (auth change, picker open with entitlements).
    pub fn trigger_refresh_with_credentials(
        self: &Arc<Self>,
        trigger: RefreshTrigger,
        credentials: Option<PrimeCredentials>,
    ) {
        let catalog = Arc::clone(self);
        // Fire-and-forget: the spawned task must never keep the runtime
        // alive on its own and must never propagate errors.
        tokio::spawn(async move {
            let force = trigger.forced();
            let refreshed = catalog
                .provider_cache
                .refresh(
                    PUBLIC_SCOPE,
                    RefreshOptions {
                        force,
                        headers: Vec::new(),
                        is_current: None,
                    },
                )
                .await;
            if let Some(credentials) = credentials {
                let inference = credentials.as_inference();
                catalog.prime_inference.refresh(&inference, force).await;
            }
            tracing::debug!(
                trigger = ?trigger,
                refreshed = refreshed.map(|models| models.len()),
                "catalog refresh settled"
            );
        });
    }

    /// The hourly background refresh loop. One loop per catalog instance: the process-shared
    /// catalog (pa-core's `catalog_chain`) serves the whole process, so the first caller arms it
    /// and later calls are no-ops.
    pub fn spawn_hourly_refresh(
        self: &Arc<Self>,
        credentials: impl Fn() -> Option<PrimeCredentials> + Send + Sync + 'static,
    ) {
        if self.hourly_loop.set(()).is_err() {
            return;
        }
        let catalog = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                crate::CATALOG_REFRESH_INTERVAL_MS,
            ));
            loop {
                interval.tick().await;
                let credentials = credentials();
                catalog.trigger_refresh_with_credentials(RefreshTrigger::Hourly, credentials);
            }
        });
    }

    /// Await a direct (non-spawned) refresh — `refreshModelCatalog` in the
    /// TS reference; used by tests and callers that need the result.
    pub async fn refresh(&self, force: bool) -> Option<Vec<Model>> {
        self.provider_cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force,
                    headers: Vec::new(),
                    is_current: None,
                },
            )
            .await
    }

    /// Awaited refresh of both catalog layers — the public provider catalog and, when `credentials`
    /// are given, the credentialed Prime Inference snapshot. Unlike
    /// [`ModelCatalog::trigger_refresh_with_credentials`] (fire-and-forget), `resolve` reflects the
    /// refreshed state as soon as this future returns.
    pub async fn refresh_with_credentials(
        &self,
        force: bool,
        credentials: Option<&PrimeCredentials>,
    ) {
        let _ = self
            .refresh_with_credentials_inner(force, credentials)
            .await;
    }

    /// [`ModelCatalog::refresh_with_credentials`] gated by [`RefreshTrigger`],
    /// returning a non-fatal [`CatalogRefreshReport`] detailing any
    /// fetch/validation failures and whether each failed layer kept or cleared
    /// its cached snapshot.
    pub async fn refresh_with_credentials_report(
        &self,
        trigger: RefreshTrigger,
        credentials: Option<&PrimeCredentials>,
    ) -> CatalogRefreshReport {
        self.refresh_with_credentials_inner(trigger.forced(), credentials)
            .await
    }

    async fn refresh_with_credentials_inner(
        &self,
        force: bool,
        credentials: Option<&PrimeCredentials>,
    ) -> CatalogRefreshReport {
        let provider_result = self
            .provider_cache
            .refresh_with_status(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force,
                    headers: Vec::new(),
                    is_current: None,
                },
            )
            .await;
        let (prime_inference_error, prime_inference_kept_cache, prime_inference_cache_cleared) =
            if let Some(credentials) = credentials {
                let inference = credentials.as_inference();
                let result = self
                    .prime_inference
                    .refresh_with_status(&inference, force)
                    .await;
                let kept_cache = result.error.is_some() && result.value.is_some();
                (result.error, kept_cache, result.cache_cleared)
            } else {
                (None, false, false)
            };
        let provider_kept_cache =
            provider_result.error.is_some() && provider_result.value.is_some();
        CatalogRefreshReport {
            provider_error: provider_result.error,
            provider_kept_cache,
            prime_inference_error,
            prime_inference_kept_cache,
            prime_inference_cache_cleared,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn models_json(ids: &[&str]) -> String {
        let compiled = transports::compiled_models();
        let anthropic = compiled
            .iter()
            .find(|m| m.provider == "anthropic")
            .expect("compiled anthropic");
        let models: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| {
                json!({
                    "id": id,
                    "name": id,
                    "api": anthropic.api,
                    "provider": anthropic.provider,
                    "baseUrl": anthropic.base_url,
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 128_000,
                    "maxTokens": 4_096,
                })
            })
            .collect();
        serde_json::to_string(&json!({"schemaVersion": 1, "models": models})).unwrap()
    }

    #[test]
    fn compiled_fallback_when_no_cache_and_no_bundled_asset() {
        let dir = tempfile::tempdir().unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.resolve(None);
        assert_eq!(
            models.len(),
            transports::compiled_models().len(),
            "compiled fallback"
        );
    }

    #[test]
    fn bundled_asset_beats_compiled_fallback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        let catalog = ModelCatalog::with_bundled_dir(None, Some(dir.path().into()));
        let models = catalog.resolve(None);
        assert_eq!(
            models.len(),
            1 + crate::transports::prime_inference_offline_entries().len(),
            "1 pinned bundled entry + offline prime-inference entries"
        );
        assert!(models.iter().any(|m| m.id == "bundled-a"));
    }

    #[test]
    fn disk_cache_beats_bundled_asset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        // A validated last-good disk snapshot (the shape CatalogCache writes).
        let snapshot = json!({
            "url": MODEL_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": serde_json::from_str::<serde_json::Value>(&models_json(&["cached-a"])).unwrap(),
        });
        std::fs::write(
            dir.path().join(PROVIDER_CATALOG_CACHE_FILE),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.resolve(None);
        assert!(models.iter().any(|m| m.id == "cached-a"));
        assert!(!models.iter().any(|m| m.id == "bundled-a"), "cache wins");
    }

    #[test]
    fn damaged_cache_file_falls_back_to_bundled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        std::fs::write(dir.path().join(PROVIDER_CATALOG_CACHE_FILE), "{broken").unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.resolve(None);
        assert!(models.iter().any(|m| m.id == "bundled-a"));
    }

    #[test]
    fn mid_session_refresh_never_retargets_the_active_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let before = catalog.resolve(None);
        let active = before
            .iter()
            .find(|m| m.id == "bundled-a")
            .expect("active model")
            .clone();
        let snapshot = json!({
            "url": MODEL_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 2,
            "payload": serde_json::from_str::<serde_json::Value>(&models_json(&["new-model"])).unwrap(),
        });
        std::fs::write(
            dir.path().join(PROVIDER_CATALOG_CACHE_FILE),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
        assert_eq!(active.id, "bundled-a");
        assert_eq!(
            active.base_url,
            transports::compiled_models()
                .iter()
                .find(|m| m.provider == "anthropic")
                .unwrap()
                .base_url
        );
    }

    #[test]
    fn triggers_force_per_trigger_kind() {
        assert!(RefreshTrigger::Startup.forced());
        assert!(RefreshTrigger::AuthChange.forced());
        assert!(RefreshTrigger::Reload.forced());
        assert!(!RefreshTrigger::Hourly.forced());
        assert!(!RefreshTrigger::PickerOpen.forced());
    }

    #[test]
    fn warning_note_distinguishes_kept_cleared_and_missing_caches() {
        assert_eq!(CatalogRefreshReport::default().warning_note(), None);

        let pi_revoked = CatalogRefreshReport {
            prime_inference_error: Some("Catalog request failed with status 401".into()),
            prime_inference_cache_cleared: true,
            ..Default::default()
        };
        let note = pi_revoked.warning_note().expect("warning");
        assert!(
            note.contains("cleared cached Prime Inference catalog"),
            "{note}"
        );
        assert!(!note.contains("kept cached catalog"), "{note}");

        let pi_cold_failed = CatalogRefreshReport {
            prime_inference_error: Some("timeout".into()),
            ..Default::default()
        };
        let note = pi_cold_failed.warning_note().expect("warning");
        assert!(note.contains("no cached catalog available"), "{note}");
        assert!(!note.contains("kept cached catalog"), "{note}");

        let mixed = CatalogRefreshReport {
            provider_error: Some("503".into()),
            provider_kept_cache: true,
            prime_inference_error: Some("403".into()),
            prime_inference_cache_cleared: true,
            ..Default::default()
        };
        let note = mixed.warning_note().expect("warning");
        assert!(note.contains("kept cached provider catalog"), "{note}");
        assert!(
            note.contains("cleared cached Prime Inference catalog"),
            "{note}"
        );
        assert!(!note.contains("kept cached catalog"), "{note}");

        let both_kept = CatalogRefreshReport {
            provider_error: Some("503".into()),
            provider_kept_cache: true,
            prime_inference_error: Some("503".into()),
            prime_inference_kept_cache: true,
            ..Default::default()
        };
        assert_eq!(
            both_kept.warning_note().as_deref(),
            Some("model catalog refresh failed (offline or unreachable); kept cached catalog")
        );

        let both_cold = CatalogRefreshReport {
            provider_error: Some("503".into()),
            prime_inference_error: Some("503".into()),
            ..Default::default()
        };
        assert_eq!(
            both_cold.warning_note().as_deref(),
            Some(
                "model catalog refresh failed (offline or unreachable); no cached catalog available"
            )
        );
    }

    /// The compiled Prime Inference entries as a valid snapshot payload
    /// (the parse gate needs the coverage; no marker).
    fn pi_snapshot_payload() -> serde_json::Value {
        let data: Vec<serde_json::Value> = transports::prime_inference_offline_entries()
            .iter()
            .map(|model| {
                json!({
                    "id": model.id,
                    "display_name": model.name,
                    "pricing": {
                        "input_usd_per_mtok": model.cost.input.as_f64(),
                        "output_usd_per_mtok": model.cost.output.as_f64(),
                    },
                    "specs": {
                        "context_window": model.context_window,
                        "max_output_tokens": model.max_tokens,
                        "supports_reasoning": model.reasoning,
                        "modalities": {"input": ["text"], "output": ["text"]},
                    },
                })
            })
            .collect();
        json!({ "data": data })
    }

    /// Write the Prime Inference disk snapshot for `credentials`' scope
    /// (the shape `CatalogCache` persists; a fresh process seeds its first
    /// auth-scope observation from it).
    fn write_pi_snapshot(dir: &std::path::Path, credentials: &PrimeCredentials) {
        let scope = crate::prime_inference::scope_key(
            &credentials.api_key,
            credentials.team_id.as_deref().unwrap_or_default(),
        );
        let snapshot = json!({
            "url": "http://catalog.test/api/v1/models",
            "scope": scope,
            "fetchedAt": 1,
            "payload": pi_snapshot_payload(),
        });
        std::fs::write(
            dir.join("prime-inference-models-cache.json"),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
    }

    fn account(api_key: &str, team_id: &str) -> PrimeCredentials {
        PrimeCredentials {
            api_key: api_key.to_string(),
            team_id: Some(team_id.to_string()),
        }
    }

    fn hermetic_catalog(dir: &std::path::Path) -> ModelCatalog {
        ModelCatalog::with_urls(
            Some(dir.to_path_buf()),
            Some(dir.to_path_buf()),
            "http://catalog.test/catalog",
            "http://catalog.test/api/v1",
        )
    }

    #[test]
    fn first_observation_after_a_restart_compares_against_the_stored_scope() {
        let dir = tempfile::tempdir().unwrap();
        let account_a = account("sk-a", "team-a");
        write_pi_snapshot(dir.path(), &account_a);

        let catalog = hermetic_catalog(dir.path());
        assert!(!catalog.credentials_changed(Some(&account_a)));
        assert!(!catalog.credentials_changed(Some(&account_a)));
        let account_b = account("sk-b", "team-b");
        assert!(catalog.credentials_changed(Some(&account_b)));
        assert!(!catalog.credentials_changed(Some(&account_b)));
        assert!(catalog.credentials_changed(None));
        assert!(!catalog.credentials_changed(None));
    }

    #[test]
    fn first_observation_without_a_stored_snapshot_seeds_no_scope() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = hermetic_catalog(dir.path());
        assert!(!catalog.credentials_changed(None));
        let account_a = account("sk-a", "team-a");
        assert!(catalog.credentials_changed(Some(&account_a)));
        assert!(!catalog.credentials_changed(Some(&account_a)));
    }

    #[tokio::test]
    async fn fresh_fetch_routes_skip_warning_to_sink_once_not_on_304_or_disk_reload() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let compiled = transports::compiled_models();
        let anthropic = compiled
            .iter()
            .find(|m| m.provider == "anthropic")
            .expect("compiled anthropic");
        let body = serde_json::to_string(&json!({
            "schemaVersion": 1,
            "models": [
                {
                    "id": "good-model",
                    "name": "good-model",
                    "api": anthropic.api,
                    "provider": anthropic.provider,
                    "baseUrl": anthropic.base_url,
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 128_000,
                    "maxTokens": 4_096,
                },
                {
                    "id": "bad-neg-cost",
                    "name": "bad-neg-cost",
                    "api": anthropic.api,
                    "provider": anthropic.provider,
                    "baseUrl": anthropic.base_url,
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": -1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 128_000,
                    "maxTokens": 4_096,
                }
            ]
        }))
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let ok_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let not_mod_resp = "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
            for response in [ok_resp, not_mod_resp] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let url = format!("http://{addr}/catalog");
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let catalog = ModelCatalog::with_urls(
            Some(dir.path().to_path_buf()),
            Some(dir.path().to_path_buf()),
            &url,
            "http://catalog.test/api/v1",
        );
        let sink_lines = Arc::clone(&lines);
        catalog.set_warning_sink(move |line| {
            sink_lines.lock().unwrap().push(line.to_string());
        });

        let fresh = catalog.refresh(true).await.expect("fresh 200");
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, "good-model");

        let not_modified = catalog.refresh(true).await.expect("304 keeps cache");
        assert_eq!(not_modified.len(), 1);
        server.await.unwrap();

        // Reloading the persisted snapshot from disk must stay silent.
        let reloaded = ModelCatalog::with_urls(
            Some(dir.path().to_path_buf()),
            Some(dir.path().to_path_buf()),
            &url,
            "http://catalog.test/api/v1",
        );
        let reload_lines = Arc::clone(&lines);
        reloaded.set_warning_sink(move |line| {
            reload_lines.lock().unwrap().push(line.to_string());
        });
        assert!(reloaded.resolve(None).iter().any(|m| m.id == "good-model"));

        let emitted = lines.lock().unwrap().clone();
        assert_eq!(
            emitted.len(),
            1,
            "expected exactly one fresh-fetch warning: {emitted:?}"
        );
        assert_eq!(
            emitted[0],
            "pa-models: catalog refresh skipped 1 invalid of 2 entries (kept=1, sample_ids=[\"bad-neg-cost\"])"
        );
    }
}
