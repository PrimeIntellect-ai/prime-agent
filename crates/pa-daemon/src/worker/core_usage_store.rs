use super::SessionCore;
use serde_json::json;
use std::sync::{Arc, Mutex};

/// The worker's session transcript as the engine's usage boundary: the
/// engine's billed rows land in it, and every appended row that carries
/// usage is reported to the supervisor's usage ledger.
pub(super) struct CoreUsageStore {
    pub(super) core: Arc<Mutex<SessionCore>>,
    pub(super) usage_reports: crate::usage_report::UsageReports,
}

impl pa_core::session_engine::usage_store::UsageStore for CoreUsageStore {
    /// The worker swaps `core.store` on a session replace, so a bill made
    /// before the swap lands only if its session is still the open one
    /// (the fence `emit_refinement_event_for_session` applies to events).
    fn append_model_usage(
        &self,
        session_id: String,
        usage: pa_core::session_engine::model_usage::ModelUsage,
    ) -> pa_core::session_engine::usage_store::UsageStoreFuture<'_, std::io::Result<()>> {
        let core = Arc::clone(&self.core);
        Box::pin(async move {
            let data = serde_json::to_value(&usage)?;
            let mut core = core.lock().unwrap();
            let Some(store) = core.store.as_mut() else {
                return Err(std::io::Error::other("session store not created"));
            };
            // A pathless store's id is not the engine's (lifecycle.rs keeps the in-memory
            // manager's own id), so only path-backed sessions are fenced.
            if !store.path.as_os_str().is_empty() && store.session_id() != session_id {
                return Err(std::io::Error::other(format!(
                    "bill for session {session_id} dropped: the worker moved to session {}",
                    store.session_id()
                )));
            }
            store
                .persist_entry(
                    "custom",
                    json!({
                        "customType": pa_core::session_engine::model_usage::MODEL_USAGE_CUSTOM_TYPE,
                        "data": data,
                    }),
                )
                .map(|_| ())
                .map_err(|error| std::io::Error::other(format!("{error:#}")))
        })
    }

    /// The engine builds on the store a create or a replacement installed;
    /// a replacement retires the engine, so the rebuild re-observes. The
    /// store's one row sink hands billed rows to the engine and reports
    /// every usage row.
    fn observe_billed_rows(
        &self,
        sink: pa_core::session::billed_row::BilledRowSink,
    ) -> pa_core::session_engine::usage_store::UsageStoreFuture<'_, ()> {
        let core = Arc::clone(&self.core);
        let usage_reports = self.usage_reports.clone();
        Box::pin(async move {
            if let Some(store) = core.lock().unwrap().store.as_mut() {
                store.usage_row_sink = crate::session_store::UsageRowSinkSlot(Some(Arc::new(
                    move |row: &crate::session_store::UsageRow<'_>| {
                        if let Some(billed) = &row.billed {
                            sink(billed);
                        }
                        usage_reports.report(row);
                    },
                )));
            }
        })
    }
}
