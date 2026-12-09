use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::bench::{BenchResult, Scenario};
use crate::corpus::Profile;

#[derive(Debug, Serialize, Deserialize)]
pub struct Baseline {
    pub schema: u32,
    pub entries: BTreeMap<String, BaselineEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub median_ms: f64,
    #[serde(default)]
    pub report_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

const REGRESSION_FACTOR: f64 = 2.0;

#[derive(Debug)]
pub struct Report {
    pub markdown: String,
    pub regressions: Vec<String>,
}

#[must_use]
pub fn report(results: &[BenchResult], baseline: &Baseline) -> Report {
    let mut rows = Vec::new();
    let mut notes = Vec::new();
    let mut regressions = Vec::new();
    for result in results {
        let key = format!("{}/{}", key_of(result.scenario), result.profile);
        let median = result.median_ms;
        let first_paint = result
            .first_paint
            .as_ref()
            .map_or("—".to_string(), |series| {
                format!("{:.1}", series.median_ms)
            });
        let worst_gap = result.worst_gap.as_ref().map_or("—".to_string(), |series| {
            format!("{:.1} / {:.1}", series.p95_ms, series.max_ms)
        });
        if let Some(wakeups) = &result.wakeups {
            let mut sorted = wakeups.clone();
            sorted.sort_unstable();
            notes.push(format!(
                "- {key}: {median:.0} ms CPU, {} context switches (median of {} run(s); {})",
                sorted[sorted.len() / 2],
                sorted.len(),
                result.needle
            ));
        }
        let p95 = result.p95_ms;
        let Some(entry) = baseline.entries.get(&key) else {
            rows.push(format!(
                "| {key} | {median:.1} | {p95:.1} | {first_paint} | {worst_gap} | — | — | (no baseline) |"
            ));
            continue;
        };
        let delta = median / entry.median_ms - 1.0;
        let verdict = if entry.report_only {
            "report-only".to_string()
        } else if median > entry.median_ms * REGRESSION_FACTOR {
            regressions.push(key.clone());
            "REGRESSION".to_string()
        } else {
            format!("{:+.0}%", delta * 100.0)
        };
        rows.push(format!(
            "| {key} | {median:.1} | {p95:.1} | {first_paint} | {worst_gap} | {:.1} | {:+.0}% | {verdict} |",
            entry.median_ms,
            delta * 100.0
        ));
    }
    let mut markdown = format!(
        "| scenario/profile | median ms | p95 ms | first-paint median ms | worst gap ms (p95 / max) | baseline ms | delta | verdict |\n|---|---|---|---|---|---|---|---|\n{}",
        rows.join("\n")
    );
    if !notes.is_empty() {
        markdown.push_str("\n\n");
        markdown.push_str(&notes.join("\n"));
    }
    Report {
        markdown,
        regressions,
    }
}

#[must_use]
pub fn key_of(scenario: Scenario) -> String {
    serde_json::to_value(scenario)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[must_use]
pub fn profile_key(profile: Profile) -> String {
    serde_json::to_value(profile)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[must_use]
pub fn profile_key_cache(mode: crate::corpus::CacheMode) -> String {
    serde_json::to_value(mode)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}
