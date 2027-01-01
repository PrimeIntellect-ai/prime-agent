//! The `/model` picker's catalog surface: serve the current validated
//! snapshot instantly and refresh in the background (a deliberate
//! divergence from TS, which awaits the refresh inside the request); a
//! changed snapshot broadcasts `model_catalog_changed`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::protocol::{response_success, DaemonResponse};
use crate::worker::{OutboundFrame, Worker};

/// The catalog background-refresh coalescing gate: at most one refresh
/// with one queued trailing re-arm, so concurrent opens cost one cycle.
#[derive(Default)]
pub(crate) struct RefreshGate {
    in_flight: std::sync::atomic::AtomicBool,
    queued: std::sync::atomic::AtomicBool,
}

impl Worker {
    /// `get_model_catalog`: the full catalog and configured providers from
    /// the current validated snapshot — never a network request here.
    pub(crate) fn handle_get_model_catalog(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_model_catalog") {
            return response;
        }
        let agent_dir = self.config.agent_dir.clone();
        let models_json = agent_dir.join("models.json");
        let registry = pa_core::models::ModelRegistry::create(
            pa_core::auth::AuthStorage::create(&agent_dir),
            models_json.clone(),
        );
        let available = registry
            .get_available()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let served = catalog_payload(&registry, &available);
        // An observed credential-scope change forces the refresh; the
        // observation consumes the scope, so one change forces exactly once.
        let credentials = pa_core::models::prime_credentials_for_dir(&agent_dir);
        let catalog = pa_core::models::catalog_for(Some(&models_json));
        let trigger = if catalog.credentials_changed(credentials.as_ref()) {
            pa_core::models::RefreshTrigger::AuthChange
        } else {
            pa_core::models::RefreshTrigger::PickerOpen
        };
        self.spawn_catalog_refresh(trigger, served.clone());
        response_success(None, "get_model_catalog", Some(served))
    }

    /// The background catalog refresh: the same awaited chain the TS
    /// request runs, settled off the response path; failures keep the
    /// last-good snapshot and stay silent.
    fn spawn_catalog_refresh(&self, trigger: pa_core::models::RefreshTrigger, served: Value) {
        let gate = std::sync::Arc::clone(&self.model_catalog_refresh_gate);
        if gate.in_flight.swap(true, Ordering::SeqCst) {
            // A refresh already runs: remember the request and return — the
            // running task re-arms exactly once when it lands.
            gate.queued.store(true, Ordering::SeqCst);
            return;
        }
        let agent_dir = self.config.agent_dir.clone();
        let events = Arc::clone(&self.events);
        tokio::spawn(async move {
            let mut baseline = served;
            let mut trigger = trigger;
            loop {
                let auth = pa_core::auth::AuthStorage::create(&agent_dir);
                let mut registry =
                    pa_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"));
                let available = registry
                    .refresh_available_models_with_trigger(trigger)
                    .await;
                let refreshed = catalog_payload(&registry, &available);
                if refreshed != baseline {
                    events.send(OutboundFrame::model_catalog_changed());
                }
                baseline = refreshed;
                gate.in_flight.store(false, Ordering::SeqCst);
                if !gate.queued.swap(false, Ordering::SeqCst) {
                    return;
                }
                if gate.in_flight.swap(true, Ordering::SeqCst) {
                    // A later request re-armed first; its task covers the
                    // trailing refresh.
                    return;
                }
                // The trailing re-arm stays gated: the next request's own
                // scope observation re-detects and forces any flip.
                trigger = pa_core::models::RefreshTrigger::PickerOpen;
            }
        });
    }
}

/// The wire payload of one catalog snapshot: the full catalog minus
/// unauthorized private Prime Inference models, plus sorted providers.
pub(crate) fn catalog_payload(
    registry: &pa_core::models::ModelRegistry,
    available: &[pa_types::ai::Model],
) -> Value {
    let mut providers: Vec<String> = available
        .iter()
        .map(|model| model.provider.clone())
        .collect();
    providers.sort();
    providers.dedup();
    let available_keys: std::collections::HashSet<String> = available
        .iter()
        .map(|model| format!("{}/{}", model.provider, model.id))
        .collect();
    // Canonical (provider, id) order: the served and refreshed snapshots
    // compare verbatim.
    let mut entries: Vec<&pa_types::ai::Model> = registry
        .get_all()
        .iter()
        .filter(|model| {
            !pa_core::models::is_private_prime_inference_model(model)
                || available_keys.contains(&format!("{}/{}", model.provider, model.id))
        })
        .collect();
    entries.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
    let models: Vec<Value> = entries
        .into_iter()
        .map(|model| serde_json::to_value(model).unwrap_or(Value::Null))
        .collect();
    json!({
        "models": models,
        "configuredProviders": providers,
    })
}

#[cfg(test)]
mod tests;
