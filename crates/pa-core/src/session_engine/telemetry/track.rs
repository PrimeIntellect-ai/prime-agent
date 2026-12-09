use super::{base_properties, model_category, provider_category, TelemetryClient, Value};

pub fn track_daemon_event_summary(
    client: &TelemetryClient,
    window_ms: u64,
    counts: &std::collections::BTreeMap<String, u64>,
    saved_sessions_usage_rows_max: u64,
) {
    let mut properties = base_properties("daemon");
    properties.set("kind", Value::from("summary"));
    properties.set("window_ms", Value::from(window_ms));
    for (key, count) in counts {
        properties.set(key, Value::from(*count));
    }
    if counts.contains_key("saved_sessions_list_count") {
        properties.set(
            "saved_sessions_usage_rows_max",
            Value::from(saved_sessions_usage_rows_max),
        );
    }
    client.track("daemon event", properties);
}

pub fn track_model_refused(
    client: &TelemetryClient,
    surface: &str,
    provider: &str,
    model_id: &str,
) {
    let mut properties = base_properties("daemon");
    properties.set("surface", Value::from(surface));
    properties.set(
        "provider_category",
        Value::from(provider_category(Some(provider))),
    );
    properties.set("model_category", Value::from(model_category(model_id)));
    client.track("model refused", properties);
}

pub fn track_worker_adoption(
    client: &TelemetryClient,
    boot: &str,
    adopted_live: usize,
    revived: usize,
    skipped_idle: usize,
    stopped: usize,
    failed: usize,
) {
    let mut properties = base_properties("daemon");
    properties.set("kind", Value::from("worker_adoption"));
    properties.set("boot", Value::from(boot));
    properties.set("adopted_live", Value::from(adopted_live));
    properties.set("revived", Value::from(revived));
    properties.set("skipped_idle", Value::from(skipped_idle));
    properties.set("stopped", Value::from(stopped));
    properties.set("failed", Value::from(failed));
    client.track("daemon event", properties);
}

pub fn track_catalog_refresh(client: &TelemetryClient, count: usize) {
    let mut properties = base_properties("daemon");
    properties.set("kind", Value::from("catalog_refresh"));
    properties.set("count", Value::from(count));
    client.track("daemon event", properties);
}

pub fn track_compaction_abort_declared(client: &TelemetryClient) {
    let mut properties = base_properties("daemon");
    properties.set("kind", Value::from("compaction_abort_declared"));
    properties.set("count", Value::from(1));
    client.track("daemon event", properties);
}

pub fn track_worker_children_closed(client: &TelemetryClient, count: usize) {
    let mut properties = base_properties("daemon");
    properties.set("kind", Value::from("worker_children_closed"));
    properties.set("count", Value::from(count));
    client.track("daemon event", properties);
}
