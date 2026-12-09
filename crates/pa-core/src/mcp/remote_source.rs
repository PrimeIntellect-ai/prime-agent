use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::catalog_schema::{parse_plugins_catalog, PluginsCatalog};
use pa_models::cache::PUBLIC_SCOPE;
use pa_models::fetch::MCP_SERVICE_CATALOG_URL;

pub const PLUGINS_CACHE_FILE: &str = "mcp-service-catalog.v2.json";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotEnvelope {
    url: String,
    scope: String,
    fetched_at: f64,
    payload: serde_json::Value,
}

fn snapshot_catalog(bytes: &[u8]) -> Option<PluginsCatalog> {
    let envelope: SnapshotEnvelope = serde_json::from_slice(bytes).ok()?;
    if envelope.url != MCP_SERVICE_CATALOG_URL
        || envelope.scope != PUBLIC_SCOPE
        || !envelope.fetched_at.is_finite()
    {
        return None;
    }
    let payload = serde_json::to_vec(&envelope.payload).ok()?;
    parse_plugins_catalog(&payload).ok()
}

fn cache_candidates(agent_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![agent_dir.join(PLUGINS_CACHE_FILE)];
    if let Some(parent) = agent_dir.parent() {
        candidates.push(parent.join(PLUGINS_CACHE_FILE));
        candidates.push(parent.join("catalog").join(PLUGINS_CACHE_FILE));
    }
    candidates
}

pub fn remote_plugins_snapshot(agent_dir: &Path) -> Option<PluginsCatalog> {
    cache_plugins_snapshot(agent_dir).or_else(bundled_plugins_snapshot)
}

fn cache_plugins_snapshot(agent_dir: &Path) -> Option<PluginsCatalog> {
    for path in cache_candidates(agent_dir) {
        if let Ok(bytes) = std::fs::read(&path) {
            if let Some(catalog) = snapshot_catalog(&bytes) {
                return Some(catalog);
            }
        }
    }
    None
}

pub fn bundled_plugins_snapshot() -> Option<PluginsCatalog> {
    let assets = pa_models::bundled::BundledAssets::at_package_root();
    let raw = assets.read_mcp_services()?;
    parse_plugins_catalog(raw.as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_file(entries: &serde_json::Value) -> Vec<u8> {
        let snapshot = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1_790_082_036_135_u64,
            "etag": "W/\"abc\"",
            "payload": {
                "version": 2,
                "counts": { "total": 1 },
                "entries": entries.clone(),
            }
        });
        serde_json::to_vec(&snapshot).expect("serialize snapshot")
    }

    fn cache_only_entry() -> serde_json::Value {
        serde_json::json!({
            "server": "cache-only", "service": "cache-only", "label": "Cache Only",
            "url": "https://cache-only.example/mcp", "aliases": [],
            "transport": { "type": "http", "url": "https://cache-only.example/mcp" },
            "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
            "setup": { "status": "ready" },
            "verification": { "status": "unverified" },
            "legacyBuiltin": false, "provenance": [{ "source": "prime" }]
        })
    }

    #[test]
    fn snapshot_envelope_serves() {
        let bytes = snapshot_file(&serde_json::json!([cache_only_entry()]));
        let snapshot = snapshot_catalog(&bytes).expect("the fetch lane's snapshot serves");
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.server == "cache-only"));
    }

    #[test]
    fn snapshot_serves_at_any_age() {
        let ancient = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": {
                "version": 2,
                "counts": {},
                "entries": [cache_only_entry()],
            }
        });
        let bytes = serde_json::to_vec(&ancient).expect("serialize snapshot");
        assert!(snapshot_catalog(&bytes).is_some());
    }

    #[test]
    fn foreign_snapshots_never_serve() {
        let entries = serde_json::json!([cache_only_entry()]);
        let other_url = serde_json::json!({
            "url": "https://example.com/other-catalog.json",
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": { "version": 2, "counts": {}, "entries": entries }
        });
        assert!(snapshot_catalog(&other_url.to_string().into_bytes()).is_none());
        let other_scope = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": "private",
            "fetchedAt": 1,
            "payload": { "version": 2, "counts": {}, "entries": entries }
        });
        assert!(snapshot_catalog(&other_scope.to_string().into_bytes()).is_none());
        let bare = serde_json::json!({ "version": 2, "counts": {}, "entries": entries });
        assert!(snapshot_catalog(&bare.to_string().into_bytes()).is_none());
        let stringy_fetched_at = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": "1790082036135",
            "payload": { "version": 2, "counts": {}, "entries": entries }
        });
        assert!(snapshot_catalog(&stringy_fetched_at.to_string().into_bytes()).is_none());
        let broken_payload = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": { "version": 2, "counts": {}, "entries": [{ "server": "nope" }] }
        });
        assert!(snapshot_catalog(&broken_payload.to_string().into_bytes()).is_none());
        assert!(snapshot_catalog(b"not json").is_none());
    }

    #[test]
    fn historical_locations_read_after_the_primary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        assert!(cache_plugins_snapshot(&agent).is_none());

        std::fs::write(
            dir.path().join(PLUGINS_CACHE_FILE),
            snapshot_file(&serde_json::json!([cache_only_entry()])),
        )
        .expect("write the historical-location snapshot");
        let snapshot = cache_plugins_snapshot(&agent).expect("the historical location serves");
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.server == "cache-only"));

        std::fs::write(
            agent.join(PLUGINS_CACHE_FILE),
            snapshot_file(&serde_json::json!([cache_only_entry(), {
                "server": "primary-only", "service": "primary-only",
                "label": "Primary Only", "url": "https://primary-only.example/mcp",
                "aliases": [],
                "transport": { "type": "http", "url": "https://primary-only.example/mcp" },
                "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
                "setup": { "status": "ready" },
                "verification": { "status": "unverified" },
                "legacyBuiltin": false, "provenance": [{ "source": "prime" }]
            }])),
        )
        .expect("write primary snapshot");
        let snapshot = cache_plugins_snapshot(&agent).expect("the primary path serves");
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.server == "primary-only"));
    }
}
