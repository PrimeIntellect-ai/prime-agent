use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use pa_models::{ModelCatalog, PrimeCredentials};

use crate::auth::types::PRIME_INFERENCE_PROVIDER_ID;
use crate::auth::AuthStorage;

fn models_dir(models_json_path: &Path) -> PathBuf {
    models_json_path
        .parent()
        .unwrap_or(models_json_path)
        .join("models")
}

fn shared() -> &'static Mutex<HashMap<Option<PathBuf>, Arc<ModelCatalog>>> {
    static SHARED: OnceLock<Mutex<HashMap<Option<PathBuf>, Arc<ModelCatalog>>>> = OnceLock::new();
    SHARED.get_or_init(Default::default)
}

/// # Panics
///
/// Panics if the shared catalog registry mutex is poisoned.
pub fn catalog_for(models_json_path: Option<&Path>) -> Arc<ModelCatalog> {
    let key = models_json_path.map(models_dir);
    let mut shared = shared().lock().unwrap();
    Arc::clone(
        shared
            .entry(key.clone())
            .or_insert_with(move || Arc::new(ModelCatalog::new(key))),
    )
}

/// # Panics
///
/// Panics if the shared catalog registry mutex is poisoned.
pub fn install_catalog(models_json_path: &Path, catalog: Arc<ModelCatalog>) {
    shared()
        .lock()
        .unwrap()
        .insert(Some(models_dir(models_json_path)), catalog);
}

#[must_use]
pub fn prime_credentials_for_dir(agent_dir: &Path) -> Option<PrimeCredentials> {
    let mut auth = AuthStorage::create(agent_dir);
    let api_key = auth.get_api_key(PRIME_INFERENCE_PROVIDER_ID)?;
    let team_id = auth
        .get_provider_headers(PRIME_INFERENCE_PROVIDER_ID)
        .and_then(|headers| headers.get("X-Prime-Team-ID").cloned());
    Some(PrimeCredentials { api_key, team_id })
}

#[must_use]
pub fn startup_refresh(agent_dir: &Path) -> Arc<ModelCatalog> {
    let catalog = catalog_for(Some(&agent_dir.join("models.json")));
    catalog.trigger_refresh_with_credentials(
        pa_models::RefreshTrigger::Startup,
        prime_credentials_for_dir(agent_dir),
    );
    catalog
}

pub fn spawn_hourly_refresh(agent_dir: &Path) {
    let catalog = catalog_for(Some(&agent_dir.join("models.json")));
    let dir = agent_dir.to_path_buf();
    catalog.spawn_hourly_refresh(move || prime_credentials_for_dir(&dir));
}
