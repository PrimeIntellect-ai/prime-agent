//! Compat regressions (spec §5.2) over the generic `CatalogCache` and a
//! scripted local HTTP server: fake future versions keep last-good
//! silently, malformed entries skip, failures keep state unchanged,
//! hourly gating + coalescing hold, and scopes isolate accounts.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use pa_models::cache::{CatalogCache, RefreshOptions, PUBLIC_SCOPE};
use pa_models::fetch::CatalogFetcher;
use pa_models::pinning::{parse_provider_model_catalog, PinnedTemplates};
use pa_models::prime_inference::{PrimeInferenceCatalog, PrimeInferenceCredentials};
use serde_json::{json, Value};

/// A cache over the models catalog parse pipeline (the same closure
/// `ModelCatalog` installs in production), aimed at the mock server.
fn models_cache(
    dir: &std::path::Path,
    url: impl AsRef<str>,
) -> CatalogCache<Vec<pa_models::Model>> {
    let templates = PinnedTemplates::from_compiled();
    let parse: pa_models::cache::CatalogParse<Vec<pa_models::Model>> =
        Arc::new(move |payload, _scope| parse_provider_model_catalog(payload, &templates));
    CatalogCache::new(
        url.as_ref(),
        Some(dir.join("provider-model-catalog.v1.json")),
        Arc::new(CatalogFetcher::new()),
        parse,
    )
}

fn catalog_json(ids: &[&str]) -> String {
    let compiled = pa_models::transports::compiled_models();
    let anthropic = compiled.iter().find(|m| m.provider == "anthropic").unwrap();
    let models: Vec<Value> = ids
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

#[tokio::test]
async fn fresh_fetch_writes_a_validated_0600_snapshot_and_serves_it() {
    let dir = tempfile::tempdir().unwrap();
    let body = catalog_json(&["model-a"]);
    let server =
        common::MockServer::start(vec![common::ok_json(body.clone(), Some("\"e1\""))]).await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    let models = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("refreshed");
    assert!(models.iter().any(|m| m.id == "model-a"));

    let path = dir.path().join("provider-model-catalog.v1.json");
    // The mode check is unix-only (Windows inherits ACLs instead, the
    // documented TS-parity decision), so the metadata read lives inside
    // the gate: the binding would be unused on the other side.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(&path).expect("snapshot written");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "mode 0600 like the TS writeFileAtomicSync"
        );
    }
    let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["url"], server.url("/catalog"));
    assert_eq!(stored["scope"], PUBLIC_SCOPE);
    assert_eq!(stored["etag"], "\"e1\"");
    assert!(stored["fetchedAt"].as_u64().is_some());
    assert_eq!(stored["payload"]["models"][0]["id"], "model-a");

    let cache2 = models_cache(dir.path(), server.url("/catalog"));
    let models = cache2.get(PUBLIC_SCOPE).expect("disk snapshot");
    assert!(models.iter().any(|m| m.id == "model-a"));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn unsupported_future_version_keeps_last_good_silently() {
    let dir = tempfile::tempdir().unwrap();
    let good = catalog_json(&["model-a"]);
    let server = common::MockServer::start(vec![
        common::ok_json(good.clone(), None),
        common::ok_json(
            serde_json::to_string(&json!({
                "schemaVersion": 3, "models": [{"id": "v3-model"}]
            }))
            .unwrap(),
            None,
        ),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("good first refresh");
    let before = cache.get(PUBLIC_SCOPE).expect("last good");

    let after = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("kept last good");
    assert_eq!(
        after.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        before.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        "v3 payload silently keeps last-good"
    );
    let cache2 = models_cache(dir.path(), server.url("/catalog"));
    assert!(cache2
        .get(PUBLIC_SCOPE)
        .expect("disk snapshot intact")
        .iter()
        .any(|m| m.id == "model-a"));
}

#[tokio::test]
async fn malformed_model_entry_skips_and_the_refresh_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = pa_models::transports::compiled_models();
    let anthropic = compiled.iter().find(|m| m.provider == "anthropic").unwrap();
    let body = json!({"schemaVersion": 1, "models": [
        {"id": "broken-entry", "api": anthropic.api, "provider": anthropic.provider,
         "baseUrl": anthropic.base_url, "contextWindow": 0},
        {"id": "good-entry", "name": "good", "api": anthropic.api,
         "provider": anthropic.provider, "baseUrl": anthropic.base_url,
         "reasoning": false, "input": ["text"],
         "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
         "contextWindow": 128_000, "maxTokens": 4_096},
    ]});
    let server = common::MockServer::start(vec![common::ok_json(
        serde_json::to_string(&body).unwrap(),
        None,
    )])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    let models = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("refresh succeeds");
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["good-entry"], "bad entry skipped, refresh kept");
}

#[tokio::test]
async fn network_failure_and_oversize_keep_state_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["model-a"]), None),
        common::status(500, "Internal Server Error"),
    ])
    .await;
    let url = server.url("/catalog");
    let cache = models_cache(dir.path(), url.clone());
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("good refresh");
    let before: Vec<String> = cache
        .get(PUBLIC_SCOPE)
        .expect("snapshot")
        .iter()
        .map(|m| m.id.clone())
        .collect();

    let after = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("last good kept");
    assert_eq!(
        after.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        before,
        "state unchanged after a failed fetch"
    );

    let oversize = common::MockServer::start(vec![common::oversized_header()]).await;
    let big = models_cache(dir.path(), oversize.url("/catalog"));
    assert!(big
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            }
        )
        .await
        .is_none());
    assert!(
        big.get(PUBLIC_SCOPE).is_none(),
        "oversized body never produces a snapshot"
    );
}

#[tokio::test]
async fn hourly_gating_skips_recent_attempts_and_force_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let server =
        common::MockServer::start(vec![common::ok_json(catalog_json(&["model-a"]), None)]).await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");
    assert_eq!(server.request_count(), 1);

    cache
        .refresh(PUBLIC_SCOPE, RefreshOptions::default())
        .await
        .expect("served from snapshot");
    assert_eq!(server.request_count(), 1, "hourly gating");

    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("forced refresh");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn concurrent_refreshes_coalesce_into_one_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let server =
        common::MockServer::start(vec![common::ok_json(catalog_json(&["model-a"]), None)]).await;
    let cache = Arc::new(models_cache(dir.path(), server.url("/catalog")));
    let a = cache.refresh(
        PUBLIC_SCOPE,
        RefreshOptions {
            force: true,
            ..Default::default()
        },
    );
    let b = cache.refresh(
        PUBLIC_SCOPE,
        RefreshOptions {
            force: true,
            ..Default::default()
        },
    );
    let (a, b) = tokio::join!(a, b);
    assert!(a.is_some());
    assert!(b.is_some());
    assert_eq!(
        server.request_count(),
        1,
        "in-flight refreshes coalesce per source"
    );
}

#[tokio::test]
async fn not_modified_keeps_snapshot_and_updates_fetched_at() {
    let dir = tempfile::tempdir().unwrap();
    let cache_path = dir.path().join("provider-model-catalog.v1.json");
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["model-a"]), Some("\"e1\"")),
        common::not_modified(),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");

    let mut before: Value = serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    before["fetchedAt"] = json!(1);
    std::fs::write(&cache_path, serde_json::to_vec(&before).unwrap()).unwrap();
    let before_payload_bytes = serde_json::to_vec(&before["payload"]).unwrap();

    let models = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("304 keeps snapshot");
    assert!(models.iter().any(|m| m.id == "model-a"));
    let stored: Value = serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    assert_eq!(stored["etag"], "\"e1\"", "etag reused after 304");
    assert_eq!(
        serde_json::to_vec(&stored["payload"]).unwrap(),
        before_payload_bytes,
        "304 keeps the stored payload byte-identical"
    );
    assert!(
        stored["fetchedAt"].as_u64().unwrap() > 1,
        "304 bumps fetchedAt"
    );
}

#[tokio::test]
async fn not_modified_preserves_external_disk_cache_merge() {
    let dir = tempfile::tempdir().unwrap();
    let cache_path = dir.path().join("provider-model-catalog.v1.json");
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["model-a"]), Some("\"e1\"")),
        common::not_modified(),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");

    // External tooling merges an additional valid model into the on-disk cache
    // while the daemon is already running with `model-a` in memory.
    let merged_payload: Value =
        serde_json::from_str(&catalog_json(&["model-a", "externally-merged-model"])).unwrap();
    let mut on_disk: Value = serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    on_disk["fetchedAt"] = json!(1);
    on_disk["payload"] = merged_payload.clone();
    std::fs::write(&cache_path, serde_json::to_vec(&on_disk).unwrap()).unwrap();
    let expected_payload_bytes = serde_json::to_vec(&merged_payload).unwrap();

    let refreshed = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("304 preserves external merge");
    let ids: Vec<&str> = refreshed.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["model-a", "externally-merged-model"]);

    let stored: Value = serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_vec(&stored["payload"]).unwrap(),
        expected_payload_bytes,
        "external disk-cache merge survives 304 byte-for-byte"
    );
    assert_eq!(stored["etag"], "\"e1\"");
    assert!(stored["fetchedAt"].as_u64().unwrap() > 1);
}

#[tokio::test]
async fn prime_inference_cache_is_scope_keyed_and_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let ids: Vec<String> = compiled.iter().map(|m| m.id.clone()).take(60).collect();
    let entry = |id: &str| {
        json!({
            "id": id,
            "display_name": id,
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
            "specs": {
                "context_window": 200_000, "max_output_tokens": 32_768,
                "supports_reasoning": true,
                "modalities": {"input": ["text"], "output": ["text"]},
            },
        })
    };
    let mut data: Vec<Value> = ids.iter().map(|id| entry(id)).collect();
    data.push(entry("internal/team-a-secret"));
    let payload = json!({"data": data}).to_string();
    let server = common::MockServer::start(vec![common::ok_json(payload, None)]).await;
    let base = {
        let url = server.url("/api/v1");
        url.trim_end_matches("/models").to_string()
    };
    let catalog = PrimeInferenceCatalog::with_base_url(Some(PathBuf::from(dir.path())), &base);

    let team_a = PrimeInferenceCredentials {
        api_key: "key-a".into(),
        team_id: Some("team-a".into()),
    };
    let team_b = PrimeInferenceCredentials {
        api_key: "key-b".into(),
        team_id: Some("team-b".into()),
    };

    let a = catalog
        .refresh(&team_a, true)
        .await
        .expect("team-a live models");
    assert_eq!(
        a.len(),
        61,
        "public live entries plus the scope's private route"
    );
    assert!(
        a.iter().any(|m| m.id == "internal/team-a-secret"),
        "the scoped snapshot carries the account's private routes"
    );
    let request = &server.recorded_requests()[0];
    assert!(request.contains("authorization: Bearer key-a"), "{request}");
    assert!(request.contains("x-prime-team-id: team-a"), "{request}");

    assert!(
        catalog.get(&team_b).is_none(),
        "account B sees nothing from account A's scope"
    );

    let fresh = PrimeInferenceCatalog::with_base_url(Some(PathBuf::from(dir.path())), &base);
    assert!(
        fresh.get(&team_a).is_some(),
        "A's scope reloads its own disk snapshot"
    );
    assert!(
        fresh.get(&team_b).is_none(),
        "B's scope stays empty across processes"
    );
    let stored: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("prime-inference-models-cache.json")).unwrap(),
    )
    .unwrap();
    let expected_scope = pa_models::prime_inference::scope_key("key-a", "team-a");
    assert_eq!(stored["scope"], expected_scope, "scope fingerprint on disk");
}

/// The scoped snapshot is the private-route authorization: a normal public
/// response without a private route revokes it, while empty, malformed,
/// private-only (zero public routes), or failed fetches fail validation and
/// keep the last-good snapshot, so they can never wipe the public routes.
#[tokio::test]
async fn private_routes_revoke_through_normal_responses_but_public_routes_survive_invalid_ones() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let entry = |id: &str| {
        json!({
            "id": id,
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
            "specs": {
                "context_window": 200_000, "max_output_tokens": 32_768,
                "supports_reasoning": true,
                "modalities": {"input": ["text"], "output": ["text"]},
            },
        })
    };
    let public: Vec<Value> = compiled.iter().map(|m| entry(&m.id)).collect();
    let mut entitled = public.clone();
    entitled.push(entry("internal/entitled"));
    let server = common::MockServer::start(vec![
        common::ok_json(json!({"data": entitled}).to_string(), None),
        common::ok_json(json!({"data": []}).to_string(), None),
        common::ok_json("{not valid json", None),
        common::ok_json(
            json!({"data": [{"id": "bad/no-pricing"}]}).to_string(),
            None,
        ),
        common::ok_json(
            json!({"data": [entry("internal/entitled")]}).to_string(),
            None,
        ),
        common::status(503, "Service Unavailable"),
        common::ok_json(json!({"data": public}).to_string(), None),
    ])
    .await;
    let catalog = PrimeInferenceCatalog::with_base_url(
        Some(PathBuf::from(dir.path())),
        &server.url("/api/v1"),
    );
    let creds = PrimeInferenceCredentials {
        api_key: "key-a".into(),
        team_id: Some("team-a".into()),
    };
    let has = |models: &[pa_models::Model], id: &str| models.iter().any(|m| m.id == id);

    let entitled = catalog.refresh(&creds, true).await.expect("entitled fetch");
    assert!(has(&entitled, "internal/entitled"));

    for bad in [
        "empty",
        "malformed-json",
        "all-malformed",
        "private-only",
        "http-503",
    ] {
        let _ = catalog.refresh(&creds, true).await;
        let kept = catalog.get(&creds).expect("last-good snapshot kept");
        assert_eq!(
            kept.len(),
            compiled.len() + 1,
            "{bad} response kept every route"
        );
    }

    let revoked = catalog.refresh(&creds, true).await.expect("normal fetch");
    assert!(!has(&revoked, "internal/entitled"), "private route revoked");
    assert_eq!(revoked.len(), compiled.len(), "public routes kept");
}

#[tokio::test]
async fn unauthorized_prime_inference_clears_only_that_scope() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let ids: Vec<String> = compiled.iter().map(|m| m.id.clone()).take(60).collect();
    let data: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
                "specs": {
                    "context_window": 200_000, "max_output_tokens": 32_768,
                    "supports_reasoning": true,
                    "modalities": {"input": ["text"], "output": ["text"]},
                },
            })
        })
        .collect();
    let payload = json!({"data": data}).to_string();
    let server = common::MockServer::start(vec![
        common::ok_json(payload, None),
        common::status(401, "Unauthorized"),
        common::ok_json(json!({"data": []}).to_string(), None),
    ])
    .await;
    let base = {
        let url = server.url("/api/v1");
        url.trim_end_matches("/models").to_string()
    };
    let catalog = PrimeInferenceCatalog::with_base_url(Some(PathBuf::from(dir.path())), &base);

    let creds = PrimeInferenceCredentials {
        api_key: "key-a".into(),
        team_id: Some("team-a".into()),
    };
    let other = PrimeInferenceCredentials {
        api_key: "key-z".into(),
        team_id: Some("team-z".into()),
    };
    assert!(catalog.refresh(&creds, true).await.is_some(), "good fetch");
    assert!(catalog.get(&creds).is_some());

    assert!(catalog.refresh(&creds, true).await.is_none(), "401");
    assert!(catalog.get(&creds).is_none(), "scope cleared");
    assert!(
        !dir.path()
            .join("prime-inference-models-cache.json")
            .exists(),
        "cache file removed"
    );
    assert!(catalog.get(&other).is_none());
}

#[tokio::test]
async fn mid_session_refresh_never_retargets() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["before-model"]), None),
        common::ok_json(catalog_json(&["after-model"]), None),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    let first = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");
    let active = first
        .iter()
        .find(|m| m.id == "before-model")
        .expect("active model")
        .clone();
    let _ = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("second refresh");
    assert_eq!(active.id, "before-model");
    assert_eq!(active.api, "anthropic-messages");
}

/// Fire-and-forget safety: a caller that drops its `refresh` mid-fetch
/// must not poison the coalescing gate.
#[tokio::test]
async fn a_dropped_refresh_resolves_the_gate_and_the_next_refresh_starts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start_scripted(vec![
        common::Scripted::Delayed(
            common::ok_json(catalog_json(&["model-a"]), None),
            std::time::Duration::from_secs(5),
        ),
        common::Scripted::Response(common::ok_json(catalog_json(&["model-b"]), None)),
    ])
    .await;
    let cache = Arc::new(models_cache(dir.path(), server.url("/catalog")));

    // A coalesced waiter joins the dropped driver: it must wake with a
    // failed refresh (None), never hang on the abandoned gate. The driver
    // drops once the server holds its fetch; the 2s bound fails the test
    // instead of wedging it.
    let dropped = async {
        tokio::select! {
            _ = cache.refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            ) => panic!("the held fetch settled before the drop"),
            () = server.wait_for_requests(1) => {}
        }
    };
    let joined = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        cache.refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        ),
    );
    let ((), joined) = tokio::join!(dropped, joined);
    let joined = joined.expect("the coalesced waiter wakes on the abandoned gate");
    assert!(
        joined.is_none(),
        "a dropped refresh resolves as a failed one"
    );

    let next = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert!(next.is_some(), "the next refresh starts a fresh fetch");
    assert!(
        next.as_ref()
            .is_some_and(|models| { models.iter().any(|model| model.id == "model-b") }),
        "the fresh fetch lands"
    );
    assert!(
        server.request_count() >= 2,
        "a fresh fetch ran after the abandoned one"
    );
}

/// The first tokio tick fires immediately (a supervisor boot warms the
/// caches without waiting an hour) and the tick's fetch arms the hourly
/// gate, so an immediate second attempt stays inside the window.
#[tokio::test]
async fn the_hourly_loop_refreshes_through_the_credentials_closure() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let ids: Vec<String> = compiled.iter().map(|m| m.id.clone()).take(60).collect();
    let entry = |id: &str| {
        json!({
            "id": id,
            "display_name": id,
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
            "specs": {
                "context_window": 200_000, "max_output_tokens": 32_768,
                "supports_reasoning": true,
                "modalities": {"input": ["text"], "output": ["text"]},
            },
        })
    };
    let data: Vec<Value> = ids.iter().map(|id| entry(id)).collect();
    let pi_payload = json!({"data": data}).to_string();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["hourly-model"]), None),
        common::ok_json(pi_payload, None),
    ])
    .await;
    let catalog = Arc::new(pa_models::ModelCatalog::with_urls(
        Some(dir.path().join("models")),
        Some(dir.path().to_path_buf()),
        &server.url("/catalog"),
        &server.url("/api/v1"),
    ));
    let credentials = pa_models::PrimeCredentials {
        api_key: "sk-hourly".into(),
        team_id: Some("team-hourly".into()),
    };
    let hourly = Arc::clone(&catalog);
    hourly.spawn_hourly_refresh(move || Some(credentials.clone()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while server.request_count() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the hourly loop's first tick never fetched"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let heads = server.recorded_requests();
    assert!(
        heads.iter().any(|head| head.contains("/catalog")),
        "the provider catalog layer refreshed"
    );
    let pi_fetch = heads
        .iter()
        .find(|head| head.contains("/models"))
        .expect("the credentialed layer refreshed");
    assert!(
        pi_fetch.contains("authorization: Bearer sk-hourly"),
        "{pi_fetch}"
    );
    assert!(
        pi_fetch.contains("x-prime-team-id: team-hourly"),
        "{pi_fetch}"
    );
    // The hourly gate: an immediate second attempt serves the cached
    // snapshot with no fetch (the awaited call is the gate's own path, so
    // the count is settled at the assert, not raced).
    let gated = catalog.refresh(false).await;
    assert!(gated.is_some_and(|models| { models.iter().any(|model| model.id == "hourly-model") }));
    assert_eq!(server.request_count(), 2, "one fetch per layer per window");
}

fn pi_payload_with_null_specs_row(id: &str) -> String {
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let mut data: Vec<Value> = compiled
        .iter()
        .map(|model| {
            json!({
                "id": model.id,
                "display_name": model.name,
                "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
                "specs": {
                    "context_window": 200_000,
                    "max_output_tokens": 32_768,
                    "supports_reasoning": true,
                    "modalities": {"input": ["text"], "output": ["text"]},
                },
            })
        })
        .collect();
    data.push(json!({
        "id": id,
        "display_name": "Test Reparse Model",
        "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
        "specs": null,
    }));
    json!({"data": data}).to_string()
}

fn write_provider_catalog_snapshot(
    dir: &std::path::Path,
    id: &str,
    name: &str,
    context_window: u64,
    max_tokens: u64,
) {
    let snapshot = json!({
        "url": "https://example.com/catalog",
        "scope": PUBLIC_SCOPE,
        "fetchedAt": 1,
        "payload": {
            "schemaVersion": 1,
            "models": [{
                "id": id,
                "name": name,
                "api": "openai-completions",
                "provider": "openai",
                "baseUrl": "https://api.openai.com/v1",
                "reasoning": true,
                "input": ["text"],
                "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": context_window,
                "maxTokens": max_tokens,
            }],
        },
    });
    std::fs::write(
        dir.join("provider-model-catalog.v1.json"),
        serde_json::to_string(&snapshot).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn prime_inference_get_reparses_when_provider_catalog_updates() {
    let dir = tempfile::tempdir().unwrap();
    let payload = pi_payload_with_null_specs_row("openai/test-reparse-model");
    let server = common::MockServer::start(vec![common::ok_json(payload, None)]).await;
    let catalog = PrimeInferenceCatalog::with_base_url(
        Some(dir.path().to_path_buf()),
        &server.url("/api/v1"),
    );
    let creds = PrimeInferenceCredentials {
        api_key: "key-reparse".into(),
        team_id: Some("team-reparse".into()),
    };

    catalog.refresh(&creds, true).await.expect("initial fetch");
    let before = catalog.get(&creds).expect("cached snapshot");
    let row = before
        .iter()
        .find(|m| m.id == "openai/test-reparse-model")
        .expect("gateway row present");
    assert_eq!((row.context_window, row.max_tokens), (131_072, 32_768));

    write_provider_catalog_snapshot(
        dir.path(),
        "test-reparse-model",
        "Test Reparse Model",
        500_000,
        64_000,
    );

    let after = catalog.get(&creds).expect("reparsed snapshot");
    let row = after
        .iter()
        .find(|m| m.id == "openai/test-reparse-model")
        .expect("gateway row present after catalog write");
    assert_eq!((row.context_window, row.max_tokens), (500_000, 64_000));
    assert_eq!(server.request_count(), 1, "no extra PI HTTP fetch");

    write_provider_catalog_snapshot(
        dir.path(),
        "test-reparse-model",
        "Hourly Gated Reparse Model",
        600_000,
        80_000,
    );
    let gated = catalog
        .refresh(&creds, false)
        .await
        .expect("hourly-gated refresh returns reparsed snapshot");
    let row = gated
        .iter()
        .find(|m| m.id == "openai/test-reparse-model")
        .expect("gateway row present after hourly-gated refresh");
    assert_eq!((row.context_window, row.max_tokens), (600_000, 80_000));
    assert_eq!(server.request_count(), 1, "hourly gate skipped HTTP fetch");

    std::fs::remove_file(dir.path().join("provider-model-catalog.v1.json")).unwrap();
    let removed = catalog.get(&creds).expect("reparsed after removal");
    let row = removed
        .iter()
        .find(|m| m.id == "openai/test-reparse-model")
        .expect("gateway row present after catalog removal");
    assert_eq!((row.context_window, row.max_tokens), (131_072, 32_768));
    assert_eq!(server.request_count(), 1, "still no extra PI HTTP fetch");
}

#[tokio::test]
async fn prime_inference_not_modified_refresh_reparses_when_provider_catalog_updates() {
    let dir = tempfile::tempdir().unwrap();
    let payload = pi_payload_with_null_specs_row("openai/test-reparse-model");
    let server = common::MockServer::start(vec![
        common::ok_json(payload, Some("\"pi-e1\"")),
        common::not_modified(),
    ])
    .await;
    write_provider_catalog_snapshot(dir.path(), "test-reparse-model", "Initial", 400_000, 32_000);
    let catalog = PrimeInferenceCatalog::with_base_url(
        Some(dir.path().to_path_buf()),
        &server.url("/api/v1"),
    );
    let creds = PrimeInferenceCredentials {
        api_key: "key-304".into(),
        team_id: Some("team-304".into()),
    };

    let initial = catalog.refresh(&creds, true).await.expect("initial fetch");
    let row = initial
        .iter()
        .find(|m| m.id == "openai/test-reparse-model")
        .expect("gateway row present");
    assert_eq!((row.context_window, row.max_tokens), (400_000, 32_000));

    write_provider_catalog_snapshot(
        dir.path(),
        "test-reparse-model",
        "Updated Provider Catalog Entry",
        500_000,
        64_000,
    );

    let refreshed = catalog
        .refresh(&creds, true)
        .await
        .expect("304 returns reparsed snapshot");
    let row = refreshed
        .iter()
        .find(|m| m.id == "openai/test-reparse-model")
        .expect("gateway row present after 304");
    assert_eq!((row.context_window, row.max_tokens), (500_000, 64_000));
    assert_eq!(server.request_count(), 2);
    assert!(
        server.recorded_requests()[1].contains("if-none-match: \"pi-e1\""),
        "second request used stored ETag: {}",
        server.recorded_requests()[1]
    );
}

fn pi_roster_payload(bundled_count: usize, null_spec_extra: usize, prefix: &str) -> String {
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let mut data: Vec<Value> = compiled
        .iter()
        .take(bundled_count)
        .map(|model| {
            json!({
                "id": model.id,
                "display_name": model.name,
                "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
                "specs": {
                    "context_window": 200_000,
                    "max_output_tokens": 32_768,
                    "supports_reasoning": true,
                    "modalities": {"input": ["text"], "output": ["text"]},
                },
            })
        })
        .collect();
    if bundled_count > 0 {
        data.push(json!({
            "id": "google/gemini-4-neon",
            "display_name": "Gemini 4 Neon",
            "pricing": {"input_usd_per_mtok": 1.25, "output_usd_per_mtok": 10.0},
            "specs": null,
        }));
        data.push(json!({
            "id": "anthropic/claude-opus-5.5",
            "display_name": "Claude Opus 5.5",
            "pricing": {"input_usd_per_mtok": 5.0, "output_usd_per_mtok": 25.0},
        }));
    }
    for i in 0..null_spec_extra {
        data.push(json!({
            "id": format!("{prefix}/model-{i}"),
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
            "specs": null,
        }));
    }
    json!({"data": data}).to_string()
}

#[tokio::test]
async fn prime_inference_small_valid_roster_with_null_specs_caches_and_invalid_responses_keep_last_good(
) {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(pi_roster_payload(3, 0, "small"), None),
        common::ok_json(pi_roster_payload(20, 28, "newvendor"), None),
        common::ok_json("{not valid json", None),
        common::ok_json(json!({"data": []}).to_string(), None),
        common::ok_json(
            json!({"data": [{"id": "bad/missing-pricing"}]}).to_string(),
            None,
        ),
        common::ok_json(
            json!({"data": [{
                "id": "internal/private-only",
                "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0}
            }]})
            .to_string(),
            None,
        ),
        common::status(503, "Service Unavailable"),
        common::ok_json(pi_roster_payload(0, 60, "zerooverlap"), None),
    ])
    .await;

    let catalog = PrimeInferenceCatalog::with_base_url(
        Some(dir.path().to_path_buf()),
        &server.url("/api/v1"),
    );
    let creds = PrimeInferenceCredentials {
        api_key: "key-small-roster".into(),
        team_id: Some("team-small".into()),
    };

    let small = catalog
        .refresh(&creds, true)
        .await
        .expect("small valid roster returned");
    assert_eq!(small.len(), 5);
    for id in ["google/gemini-4-neon", "anthropic/claude-opus-5.5"] {
        let model = small
            .iter()
            .find(|m| m.id == id)
            .expect("served row present");
        assert_eq!((model.context_window, model.max_tokens), (131_072, 32_768));
    }
    assert!(dir
        .path()
        .join("prime-inference-models-cache.json")
        .exists());
    let reloaded = PrimeInferenceCatalog::with_base_url(
        Some(dir.path().to_path_buf()),
        &server.url("/api/v1"),
    );
    assert_eq!(reloaded.get(&creds).expect("reloaded from disk").len(), 5);

    let fifty = catalog
        .refresh(&creds, true)
        .await
        .expect("50-row roster returned");
    assert_eq!(fifty.len(), 50);

    for label in [
        "malformed-json",
        "empty-data",
        "all-malformed-rows",
        "private-only",
        "http-503",
    ] {
        let res = catalog.refresh(&creds, true).await;
        assert_eq!(
            res.as_ref().map(Vec::len),
            Some(50),
            "{label} keeps last-good result"
        );
        assert_eq!(
            catalog.get(&creds).as_ref().map(Vec::len),
            Some(50),
            "{label} keeps cache"
        );
    }

    let sixty = catalog
        .refresh(&creds, true)
        .await
        .expect("60 zero-overlap rows returned");
    assert_eq!(sixty.len(), 60);
    assert_eq!(catalog.get(&creds).expect("60 rows cached").len(), 60);
}

fn pi_reload_payload(extra: Option<&str>) -> String {
    let compiled = pa_models::transports::prime_inference_offline_entries();
    let entry = |id: &str| {
        json!({
            "id": id,
            "display_name": id,
            "pricing": {"input_usd_per_mtok": 1.0, "output_usd_per_mtok": 2.0},
            "specs": {
                "context_window": 200_000, "max_output_tokens": 32_768,
                "supports_reasoning": true,
                "modalities": {"input": ["text"], "output": ["text"]},
            },
        })
    };
    let mut data: Vec<Value> = compiled.iter().map(|m| entry(&m.id)).collect();
    if let Some(id) = extra {
        data.push(entry(id));
    }
    json!({"data": data}).to_string()
}

#[tokio::test]
async fn force_refresh_report_bypasses_ttl_and_reports_offline_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let pi_with = pi_reload_payload;

    let server = common::MockServer::start(vec![
        // Initial warm-up
        common::ok_json(catalog_json(&["provider-v1"]), None),
        common::ok_json(pi_with(Some("live/initial-marker")), None),
        // Forced refresh within TTL publishes new models on both layers
        common::ok_json(catalog_json(&["provider-v2"]), None),
        common::ok_json(pi_with(Some("z-ai/glm-5.4")), None),
        // Offline / server error on subsequent forced refresh
        common::status(503, "Service Unavailable"),
        common::status(503, "Service Unavailable"),
    ])
    .await;

    let catalog = pa_models::ModelCatalog::with_urls(
        Some(dir.path().join("models")),
        Some(dir.path().to_path_buf()),
        &server.url("/catalog"),
        &server.url("/api/v1"),
    );
    let credentials = pa_models::PrimeCredentials {
        api_key: "sk-reload".into(),
        team_id: Some("team-reload".into()),
    };

    // Initial warm-up
    let warm = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Startup, Some(&credentials))
        .await;
    assert!(warm.is_ok(), "warm refresh must succeed: {warm:?}");
    assert!(warm.warning_note().is_none());
    assert_eq!(server.request_count(), 2);

    // Non-forced refresh inside the 1-hour TTL is gated (no network requests).
    let gated = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::PickerOpen, Some(&credentials))
        .await;
    assert!(gated.is_ok());
    assert_eq!(server.request_count(), 2, "gated refresh must not fetch");

    // Forced refresh bypasses the 1-hour TTL and picks up newly published models.
    let forced = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Reload, Some(&credentials))
        .await;
    assert!(forced.is_ok(), "forced refresh must succeed: {forced:?}");
    assert!(forced.warning_note().is_none());
    assert_eq!(server.request_count(), 4);
    let resolved = catalog.resolve(Some(&credentials));
    assert!(resolved.iter().any(|m| m.id == "provider-v2"));
    assert!(resolved.iter().any(|m| m.id == "z-ai/glm-5.4"));

    // Forced refresh when upstream fails keeps last-good snapshots and reports a warning.
    let failed = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Reload, Some(&credentials))
        .await;
    assert!(!failed.is_ok());
    assert!(failed.provider_error.is_some());
    assert!(failed.provider_kept_cache);
    assert!(failed.prime_inference_error.is_some());
    assert!(failed.prime_inference_kept_cache);
    assert!(!failed.prime_inference_cache_cleared);
    assert!(
        failed
            .warning_note()
            .as_deref()
            .is_some_and(|note| note.contains("kept cached catalog")),
        "expected non-fatal offline warning: {failed:?}"
    );
    let after_failure = catalog.resolve(Some(&credentials));
    assert!(
        after_failure.iter().any(|m| m.id == "provider-v2"),
        "last-good provider catalog preserved"
    );
    assert!(
        after_failure.iter().any(|m| m.id == "z-ai/glm-5.4"),
        "last-good Prime Inference catalog preserved"
    );
}

#[tokio::test]
async fn reload_401_clears_cached_prime_inference_and_warns_accurately() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["provider-v1"]), None),
        common::ok_json(pi_reload_payload(Some("internal/revoked-route")), None),
        common::ok_json(catalog_json(&["provider-v1"]), None),
        common::status(401, "Unauthorized"),
        common::ok_json(catalog_json(&["provider-v1"]), None),
        common::status(401, "Unauthorized"),
    ])
    .await;

    let catalog = pa_models::ModelCatalog::with_urls(
        Some(dir.path().join("models")),
        Some(dir.path().to_path_buf()),
        &server.url("/catalog"),
        &server.url("/api/v1"),
    );
    let credentials = pa_models::PrimeCredentials {
        api_key: "sk-revoked".into(),
        team_id: Some("team-revoked".into()),
    };

    let warm = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Startup, Some(&credentials))
        .await;
    assert!(warm.is_ok(), "warm refresh must succeed: {warm:?}");
    assert!(catalog
        .resolve(Some(&credentials))
        .iter()
        .any(|m| m.id == "internal/revoked-route"));

    // 401 clears the credential-scoped Prime Inference cache and must not claim it was kept.
    let revoked = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Reload, Some(&credentials))
        .await;
    assert!(!revoked.is_ok());
    assert!(revoked.provider_error.is_none());
    assert!(revoked.prime_inference_error.is_some());
    assert!(!revoked.prime_inference_kept_cache);
    assert!(revoked.prime_inference_cache_cleared);
    let revoked_note = revoked.warning_note().expect("401 must surface a warning");
    assert!(
        !revoked_note.contains("kept cached catalog"),
        "{revoked_note}"
    );
    assert!(
        revoked_note.contains("cleared cached Prime Inference catalog"),
        "{revoked_note}"
    );
    assert!(catalog
        .live_prime_inference_snapshot(&credentials)
        .is_none());
    assert!(!catalog
        .resolve(Some(&credentials))
        .iter()
        .any(|m| m.id == "internal/revoked-route"));

    // Repeating reload while still 401 has no cached PI snapshot left to clear.
    let still_revoked = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Reload, Some(&credentials))
        .await;
    assert!(!still_revoked.prime_inference_kept_cache);
    assert!(!still_revoked.prime_inference_cache_cleared);
    let still_note = still_revoked
        .warning_note()
        .expect("repeated 401 must surface a warning");
    assert!(!still_note.contains("kept cached catalog"), "{still_note}");
    assert!(
        still_note.contains("no cached catalog available"),
        "{still_note}"
    );
}

#[tokio::test]
async fn reload_mixed_provider_failure_and_prime_inference_403_warns_accurately() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["provider-v1"]), None),
        common::ok_json(pi_reload_payload(Some("internal/revoked-route")), None),
        common::status(503, "Service Unavailable"),
        common::status(403, "Forbidden"),
    ])
    .await;

    let catalog = pa_models::ModelCatalog::with_urls(
        Some(dir.path().join("models")),
        Some(dir.path().to_path_buf()),
        &server.url("/catalog"),
        &server.url("/api/v1"),
    );
    let credentials = pa_models::PrimeCredentials {
        api_key: "sk-revoked".into(),
        team_id: Some("team-revoked".into()),
    };

    let warm = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Startup, Some(&credentials))
        .await;
    assert!(warm.is_ok(), "warm refresh must succeed: {warm:?}");

    let mixed = catalog
        .refresh_with_credentials_report(pa_models::RefreshTrigger::Reload, Some(&credentials))
        .await;
    assert!(mixed.provider_error.is_some());
    assert!(mixed.provider_kept_cache);
    assert!(mixed.prime_inference_error.is_some());
    assert!(!mixed.prime_inference_kept_cache);
    assert!(mixed.prime_inference_cache_cleared);
    let mixed_note = mixed
        .warning_note()
        .expect("mixed failure must surface a warning");
    assert!(!mixed_note.contains("kept cached catalog"), "{mixed_note}");
    assert!(
        mixed_note.contains("kept cached provider catalog")
            && mixed_note.contains("cleared cached Prime Inference catalog"),
        "{mixed_note}"
    );
    assert!(!catalog
        .resolve(Some(&credentials))
        .iter()
        .any(|m| m.id == "internal/revoked-route"));
}
