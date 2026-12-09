use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use pa_types::ai::{Usage, UsageCost};
use pa_types::JsNumber;
use serde::{Deserialize, Serialize};

pub(crate) use pa_core::session::billed_row::{billed_line, BilledRow, ScanUsage};
use pa_core::session_engine::compaction_exec::{add_assistant_usage, subtract_assistant_usage};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
}

impl Eq for SessionUsageSummary {}

#[must_use]
pub fn session_usage_summary_from(usage: &Usage) -> Option<SessionUsageSummary> {
    let input_tokens = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    if input_tokens == 0 && usage.output == 0 && usage.cost.total.as_f64() == 0.0 {
        return None;
    }
    Some(SessionUsageSummary {
        input_tokens,
        output_tokens: usage.output,
        cost: usage.cost.total.as_f64(),
    })
}

#[derive(Default, Clone)]
struct AssistantUsageById {
    entries: Vec<(String, Usage)>,
    index: std::collections::HashMap<String, usize>,
}

impl AssistantUsageById {
    fn contains(&self, id: &str) -> bool {
        self.index.contains_key(id)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    fn set(&mut self, id: &str, usage: Usage) {
        if let Some(at) = self.index.get(id) {
            self.entries[*at].1 = usage;
        } else {
            self.index.insert(id.to_string(), self.entries.len());
            self.entries.push((id.to_string(), usage));
        }
    }
}

impl Serialize for AssistantUsageById {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.entries
                .iter()
                .map(|(id, usage)| (id.as_str(), PersistedUsage::from(*usage))),
        )
    }
}

impl<'de> Deserialize<'de> for AssistantUsageById {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<(String, PersistedUsage)>::deserialize(deserializer)?;
        let mut map = AssistantUsageById::default();
        for (id, usage) in entries {
            map.set(&id, Usage::from(usage));
        }
        Ok(map)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionUsageTotals {
    pub own: Usage,
    pub total: Usage,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedUsage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    total_tokens: u64,
    cost_input: u64,
    cost_output: u64,
    cost_cache_read: u64,
    cost_cache_write: u64,
    cost_total: u64,
}

impl From<Usage> for PersistedUsage {
    fn from(usage: Usage) -> Self {
        Self {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            total_tokens: usage.total_tokens,
            cost_input: usage.cost.input.as_f64().to_bits(),
            cost_output: usage.cost.output.as_f64().to_bits(),
            cost_cache_read: usage.cost.cache_read.as_f64().to_bits(),
            cost_cache_write: usage.cost.cache_write.as_f64().to_bits(),
            cost_total: usage.cost.total.as_f64().to_bits(),
        }
    }
}

impl From<PersistedUsage> for Usage {
    fn from(persisted: PersistedUsage) -> Self {
        Usage {
            input: persisted.input,
            output: persisted.output,
            cache_read: persisted.cache_read,
            cache_write: persisted.cache_write,
            total_tokens: persisted.total_tokens,
            cost: UsageCost {
                input: JsNumber(f64::from_bits(persisted.cost_input)),
                output: JsNumber(f64::from_bits(persisted.cost_output)),
                cache_read: JsNumber(f64::from_bits(persisted.cost_cache_read)),
                cache_write: JsNumber(f64::from_bits(persisted.cost_cache_write)),
                total: JsNumber(f64::from_bits(persisted.cost_total)),
            },
        }
    }
}

mod usage_bits {
    use super::{PersistedUsage, Usage};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub(super) fn serialize<S: Serializer>(
        value: &Usage,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        PersistedUsage::from(*value).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Usage, D::Error> {
        PersistedUsage::deserialize(deserializer).map(Usage::from)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct UsageScan {
    assistant_usage_by_id: AssistantUsageById,
    #[serde(with = "usage_bits")]
    attributed_child_usage: Usage,
    attributed_child_ids: std::collections::HashSet<String>,
    #[serde(with = "usage_bits")]
    billed_row_usage: Usage,
    billed_rows: u64,
}

impl UsageScan {
    pub(crate) fn retained_entries(&self) -> usize {
        self.assistant_usage_by_id.len() + self.attributed_child_ids.len()
    }

    pub(crate) fn fold_message(&mut self, id: &str, role: Option<&str>, usage: Option<Usage>) {
        if role != Some("assistant") {
            return;
        }
        if let Some(usage) = usage {
            self.assistant_usage_by_id.set(id, usage);
        }
    }

    pub(crate) fn fold_child_attribution(
        &mut self,
        row_id: &str,
        target_id: Option<&str>,
        child_usage: Option<Usage>,
        aggregate_usage: Option<Usage>,
    ) {
        let (Some(target_id), Some(child_usage), Some(aggregate_usage)) =
            (target_id, child_usage, aggregate_usage)
        else {
            return;
        };
        if self.assistant_usage_by_id.contains(target_id) {
            self.assistant_usage_by_id.set(target_id, aggregate_usage);
            if row_id.is_empty() || self.attributed_child_ids.insert(row_id.to_owned()) {
                add_assistant_usage(&mut self.attributed_child_usage, &child_usage);
            }
        }
    }

    /// A [`BilledRow`]'s usage: a model call made outside the agent loop.
    pub(crate) fn fold_billed_row(&mut self, row: Option<BilledRow>) {
        if let Some(row) = row {
            add_assistant_usage(&mut self.billed_row_usage, &row.usage);
            self.billed_rows += 1;
        }
    }

    /// How many rows carry usage (distinct assistant rows plus billed rows):
    /// the count the session's usage-ledger shard holds once it is complete.
    #[must_use]
    pub fn usage_rows(&self) -> u64 {
        self.assistant_usage_by_id.len() as u64 + self.billed_rows
    }

    /// The totals behind [`summary`](Self::summary): `own` subtracts the attributed child spend,
    /// `total` keeps it (the deletion capture reads both from the child's frozen file).
    #[must_use]
    pub fn totals(&self) -> SessionUsageTotals {
        let mut total = Usage::default();
        for (_, usage) in &self.assistant_usage_by_id.entries {
            add_assistant_usage(&mut total, usage);
        }
        add_assistant_usage(&mut total, &self.billed_row_usage);
        let mut own = total;
        subtract_assistant_usage(&mut own, &self.attributed_child_usage);
        SessionUsageTotals { own, total }
    }

    #[must_use]
    pub fn summary(&self) -> Option<SessionUsageSummary> {
        session_usage_summary_from(&self.totals().own)
    }
}

pub(crate) fn billed_store_row(entry: &crate::session_store::SessionEntry) -> Option<BilledRow> {
    pa_core::session::billed_row::billed_fields(&entry.type_, &entry.fields)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanEntry {
    #[serde(rename = "type", default)]
    type_: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    message: Option<ScanMessage>,
    #[serde(default)]
    target_id: Option<String>,
    #[serde(default)]
    child_usage: Option<ScanUsage>,
    #[serde(default)]
    aggregate_usage: Option<ScanUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanMessage {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    usage: Option<ScanUsage>,
}

impl ScanEntry {
    /// The usage this row bills when it is a usage row: an assistant message
    /// with a usage block, or a [`BilledRow`] (the rows
    /// [`UsageScan::usage_rows`] counts).
    fn usage_row(&self, billed: Option<&BilledRow>) -> Option<Usage> {
        match self.type_.as_str() {
            "message" => {
                let message = self.message.as_ref()?;
                if message.role.as_deref() != Some("assistant") {
                    return None;
                }
                message.usage.map(Usage::from)
            }
            "child_usage_attributed" => None,
            _ => billed.map(|row| row.usage),
        }
    }

    fn fold_into(&self, scan: &mut UsageScan, billed: Option<BilledRow>) {
        match self.type_.as_str() {
            "message" => {
                let (role, usage) = self.message.as_ref().map_or((None, None), |message| {
                    (message.role.as_deref(), message.usage.map(Usage::from))
                });
                scan.fold_message(&self.id, role, usage);
            }
            "child_usage_attributed" => scan.fold_child_attribution(
                &self.id,
                self.target_id.as_deref(),
                self.child_usage.map(Usage::from),
                self.aggregate_usage.map(Usage::from),
            ),
            _ => scan.fold_billed_row(billed),
        }
    }
}

/// Every parsable line of a transcript in file order, with the line's
/// [`BilledRow`]; invalid lines are skipped. `None` when the file cannot be read.
fn each_scan_entry(path: &Path, mut visit: impl FnMut(ScanEntry, Option<BilledRow>)) -> Option<()> {
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<ScanEntry>(trimmed) else {
            continue;
        };
        let billed = billed_line(&entry.type_, trimmed);
        visit(entry, billed);
    }
    Some(())
}

fn scan_file(path: &Path) -> Option<UsageScan> {
    let mut scan = UsageScan::default();
    each_scan_entry(path, |entry, billed| entry.fold_into(&mut scan, billed))?;
    Some(scan)
}

/// Every usage row of a transcript as `(entry id, own usage)`, in file
/// order: the rows the usage ledger records for the session. An older
/// build's `child_usage_attributed` row nets out of its target the way
/// [`UsageScan`] does (the target bills the latest aggregate minus the
/// attributed child spend), so a rewrite that persisted the folded
/// aggregate never bills the children's spend twice.
#[must_use]
pub fn read_usage_rows(path: &Path) -> Option<Vec<(String, Usage)>> {
    let mut rows: Vec<(String, Usage)> = Vec::new();
    let mut child_spend: Vec<Usage> = Vec::new();
    let mut assistant_rows: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut attribution_ids = std::collections::HashSet::new();
    each_scan_entry(path, |entry, billed| {
        if entry.type_ == "child_usage_attributed" {
            let (Some(&at), Some(child), Some(aggregate)) = (
                entry
                    .target_id
                    .as_deref()
                    .and_then(|target| assistant_rows.get(target)),
                entry.child_usage,
                entry.aggregate_usage,
            ) else {
                return;
            };
            rows[at].1 = aggregate.into();
            if entry.id.is_empty() || attribution_ids.insert(entry.id) {
                add_assistant_usage(&mut child_spend[at], &child.into());
            }
            return;
        }
        if let Some(usage) = entry.usage_row(billed.as_ref()) {
            if entry.type_ == "message" {
                assistant_rows.insert(entry.id.clone(), rows.len());
            }
            rows.push((entry.id, usage));
            child_spend.push(Usage::default());
        }
    })?;
    for ((_, usage), child) in rows.iter_mut().zip(&child_spend) {
        subtract_assistant_usage(usage, child);
    }
    Some(rows)
}

/// Whole-file own usage from one full scan (the listing surfaces read the
/// resumable `session_store::read_session_info` instead).
#[must_use]
pub fn read_own_usage_summary(path: &Path) -> Option<SessionUsageSummary> {
    scan_file(path).and_then(|scan| scan.summary())
}

/// Whole-file own + total usage from one full scan.
#[must_use]
pub fn read_session_usage(path: &Path) -> Option<SessionUsageTotals> {
    scan_file(path).map(|scan| scan.totals())
}

/// The same fold over a store's in-memory entries (the pathless worker has
/// no file to scan, but its live entries carry the rows a flush would write).
/// An entry that does not parse contributes nothing.
pub(crate) fn own_usage_summary_of(
    entries: &[crate::session_store::SessionEntry],
) -> Option<SessionUsageSummary> {
    let mut scan = UsageScan::default();
    for entry in entries {
        // `type`/`id` live on the envelope (`#[serde(flatten)] fields` keeps only
        // the rest); the usage-bearing fields deserialize borrowed.
        let Ok(mut parsed) = ScanEntry::deserialize(&entry.fields) else {
            continue;
        };
        parsed.type_.clone_from(&entry.type_);
        parsed.id.clone_from(&entry.id);
        parsed.fold_into(&mut scan, billed_store_row(entry));
    }
    scan.summary()
}

/// The usage one in-memory store row bills (the selection
/// [`read_usage_rows`] makes), with the row's [`BilledRow`].
pub(crate) fn store_usage_row(
    entry: &crate::session_store::SessionEntry,
) -> Option<(Usage, Option<BilledRow>)> {
    // `type` lives on the envelope (`#[serde(flatten)] fields` keeps only
    // the rest); the usage-bearing fields deserialize borrowed.
    let mut parsed = ScanEntry::deserialize(&entry.fields).ok()?;
    parsed.type_.clone_from(&entry.type_);
    let billed = billed_store_row(entry);
    let usage = parsed.usage_row(billed.as_ref())?;
    Some((usage, billed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn usage(input: u64, output: u64, total: f64) -> Usage {
        serde_json::from_value(json!({
            "input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": input + output,
            "cost": { "input": 0.0, "output": total, "cacheRead": 0.0, "cacheWrite": 0.0, "total": total }
        }))
        .unwrap()
    }

    fn scan_summary(lines: &[Value]) -> Option<SessionUsageSummary> {
        let mut scan = UsageScan::default();
        for line in lines {
            let entry: ScanEntry = serde_json::from_value(line.clone()).unwrap();
            let billed = billed_line(&entry.type_, &line.to_string());
            entry.fold_into(&mut scan, billed);
        }
        scan.summary()
    }

    fn message(id: &str, role: &str, usage: &Value) -> Value {
        json!({ "type": "message", "id": id, "message": { "role": role, "usage": usage } })
    }

    fn attribution(target: &str, child: Usage, aggregate: Usage) -> Value {
        json!({
            "type": "child_usage_attributed", "targetId": target,
            "childUsage": child, "aggregateUsage": aggregate
        })
    }

    #[test]
    fn duplicate_attribution_ids_subtract_once_and_preserve_latest_aggregate() {
        let assistant = message(
            "a",
            "assistant",
            &serde_json::to_value(usage(100, 10, 8.0)).unwrap(),
        );
        let mut first = attribution("a", usage(20, 2, 2.0), usage(120, 12, 10.0));
        first["id"] = json!("report-1");
        let mut second = attribution("a", usage(30, 3, 4.0), usage(150, 15, 14.0));
        second["id"] = json!("report-2");
        let mut repeated = first.clone();
        repeated["aggregateUsage"] = serde_json::to_value(usage(160, 16, 16.0)).unwrap();
        let mut full = UsageScan::default();
        for row in [&assistant, &first] {
            serde_json::from_value::<ScanEntry>(row.clone())
                .unwrap()
                .fold_into(&mut full, None);
        }
        let mut resumed: UsageScan =
            serde_json::from_slice(&serde_json::to_vec(&full).unwrap()).unwrap();
        for scan in [&mut full, &mut resumed] {
            for row in [&second, &repeated] {
                serde_json::from_value::<ScanEntry>(row.clone())
                    .unwrap()
                    .fold_into(scan, None);
            }
            assert_eq!(
                scan.totals(),
                SessionUsageTotals {
                    own: usage(110, 11, 10.0),
                    total: usage(160, 16, 16.0),
                }
            );
        }
    }

    #[test]
    fn orphan_ids_are_not_consumed_and_legacy_attributions_remain_distinct() {
        let mut orphan = attribution("a", usage(20, 2, 2.0), usage(120, 12, 10.0));
        orphan["id"] = json!("report-1");
        let assistant = message(
            "a",
            "assistant",
            &serde_json::to_value(usage(100, 10, 8.0)).unwrap(),
        );
        let missing_id = attribution("a", usage(30, 3, 4.0), usage(150, 15, 14.0));
        let mut empty_id = attribution("a", usage(40, 4, 8.0), usage(190, 19, 22.0));
        empty_id["id"] = json!("");
        let mut scan = UsageScan::default();
        for row in [
            orphan.clone(),
            assistant,
            orphan.clone(),
            orphan,
            missing_id,
            empty_id,
        ] {
            serde_json::from_value::<ScanEntry>(row)
                .unwrap()
                .fold_into(&mut scan, None);
        }
        assert_eq!(
            scan.totals(),
            SessionUsageTotals {
                own: usage(100, 10, 8.0),
                total: usage(190, 19, 22.0),
            }
        );
    }

    #[test]
    fn latest_aggregate_replaces_raw_and_child_usage_accumulates() {
        let summary = scan_summary(&[
            message(
                "a",
                "assistant",
                &json!({
                    "input": 100, "output": 10, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 110,
                    "cost": { "input": 0.0, "output": 1.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 1.0 }
                }),
            ),
            attribution("a", usage(20, 2, 0.2), usage(120, 12, 1.2)),
            attribution("a", usage(30, 3, 0.3), usage(150, 15, 1.5)),
            message(
                "b",
                "assistant",
                &json!({
                    "input": 50, "output": 5, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 55,
                    "cost": { "input": 0.0, "output": 0.5, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.5 }
                }),
            ),
        ]);
        assert_eq!(
            summary,
            Some(SessionUsageSummary {
                input_tokens: 150,
                output_tokens: 15,
                cost: 1.5
            })
        );
    }

    #[test]
    fn attribution_without_a_present_target_folds_nothing() {
        let assistant = message(
            "a",
            "assistant",
            &json!({
                "input": 40, "output": 4, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 44,
                "cost": { "input": 0.0, "output": 0.4, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.4 }
            }),
        );
        let orphan = attribution("a", usage(30, 3, 0.3), usage(70, 7, 0.7));
        let ahead_of_target = attribution("z", usage(1, 1, 0.1), usage(41, 5, 0.5));

        let before = scan_summary(&[orphan.clone(), ahead_of_target.clone(), assistant.clone()]);
        let after = scan_summary(&[assistant, orphan, ahead_of_target]);
        assert_eq!(
            before,
            Some(SessionUsageSummary {
                input_tokens: 40,
                output_tokens: 4,
                cost: 0.4
            })
        );
        assert_eq!(
            after,
            Some(SessionUsageSummary {
                input_tokens: 40,
                output_tokens: 4,
                cost: 0.7 - 0.3
            })
        );
    }

    #[test]
    fn billed_row_usage_is_added() {
        let model_usage_row = |custom_type: &str, total_tokens: u64, cost: f64| {
            json!({
                "type": "custom", "id": "r", "customType": custom_type,
                "data": { "source": "refine_review", "provider": "p", "modelId": "m",
                          "usage": { "input": 30, "output": 3, "cacheRead": 0, "cacheWrite": 0,
                                     "totalTokens": total_tokens,
                                     "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost } } }
            })
        };
        let summary = scan_summary(&[
            message(
                "a",
                "assistant",
                &json!({
                    "input": 100, "output": 10, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 110,
                    "cost": { "input": 0.0, "output": 1.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 1.0 }
                }),
            ),
            json!({
                "type": "compaction", "id": "c",
                "usage": { "input": 200, "output": 20, "cacheRead": 5, "cacheWrite": 0,
                           "totalTokens": 225,
                           "cost": { "input": 0.1, "output": 0.2, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.3 } }
            }),
            json!({
                "type": "branch_summary", "id": "b",
                "usage": { "input": 50, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                           "totalTokens": 55,
                           "cost": { "input": 0.0, "output": 0.1, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.1 } }
            }),
            model_usage_row("model_usage", 33, 0.05),
            model_usage_row("goal_state", 33, 9.0),
        ]);
        assert_eq!(
            summary,
            Some(SessionUsageSummary {
                input_tokens: 385,
                output_tokens: 38,
                cost: 1.0 + (0.3 + 0.1 + 0.05)
            })
        );
    }

    #[test]
    fn no_billable_work_is_none() {
        assert_eq!(scan_summary(&[]), None);
        assert_eq!(
            scan_summary(&[
                message(
                    "u",
                    "user",
                    &json!({ "input": 10, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 10, "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 } })
                ),
                message(
                    "a",
                    "assistant",
                    &json!({ "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 } })
                ),
            ]),
            None
        );
    }

    #[test]
    fn child_attribution_drift_clamps_at_zero() {
        let summary = scan_summary(&[
            message(
                "a",
                "assistant",
                &json!({
                    "input": 10, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 11,
                    "cost": { "input": 0.0, "output": 0.1, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.1 }
                }),
            ),
            attribution("a", usage(900, 90, 0.9), usage(10, 1, 0.1)),
        ]);
        assert_eq!(summary, None);
    }

    #[test]
    fn cost_sums_follow_insertion_order() {
        let line = |id: &str, cost: f64| {
            message(
                id,
                "assistant",
                &json!({
                    "input": 10, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 11,
                    "cost": { "input": 0.0, "output": cost, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost }
                }),
            )
        };
        let summary = scan_summary(&[line("a", 0.1), line("b", 0.2), line("c", 0.3)]);
        let cost = summary.as_ref().map(|summary| summary.cost);
        assert_eq!(cost, Some(0.1 + 0.2 + 0.3));
        assert_eq!(cost, Some(0.600_000_000_000_000_1));
    }

    #[test]
    fn partial_usage_objects_keep_the_row() {
        let summary = scan_summary(&[
            message("u", "user", &json!(null)),
            message(
                "a",
                "assistant",
                &json!({ "input": 5, "output": 1, "totalTokens": 6 }),
            ),
        ]);
        assert_eq!(
            summary,
            Some(SessionUsageSummary {
                input_tokens: 5,
                output_tokens: 1,
                cost: 0.0
            })
        );
    }

    #[test]
    fn overflowing_usage_saturates_never_panics() {
        let line = |id: &str| {
            message(
                id,
                "assistant",
                &json!({
                    "input": u64::MAX, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": u64::MAX,
                    "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
                }),
            )
        };
        let summary = scan_summary(&[line("a"), line("b")]);
        assert_eq!(
            summary,
            Some(SessionUsageSummary {
                input_tokens: u64::MAX,
                output_tokens: 2,
                cost: 0.0
            })
        );
    }

    /// The ledger import nets an older build's attribution out of its target
    /// whether the target row still holds its own call or a rewrite already
    /// persisted the folded aggregate.
    #[test]
    fn read_usage_rows_nets_attributed_child_spend_out_of_the_target() {
        let dir = std::env::temp_dir().join(format!("session-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let attributed = attribution("a", usage(30, 3, 0.3), usage(130, 13, 1.3));
        for (name, row) in [
            ("raw", usage(100, 10, 1.0)),
            ("rewritten", usage(130, 13, 1.3)),
        ] {
            let path = dir.join(format!("{name}.jsonl"));
            let assistant = message("a", "assistant", &serde_json::to_value(row).unwrap());
            std::fs::write(&path, format!("{assistant}\n{attributed}\n")).unwrap();
            let rows = read_usage_rows(&path).unwrap();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!((rows[0].1.input, rows[0].1.output), (100, 10), "{name}");
            assert!((rows[0].1.cost.total.as_f64() - 1.0).abs() < 1e-9, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_own_usage_summary_scans_a_file() {
        let dir = std::env::temp_dir().join(format!("session-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"session\",\"id\":\"s\",\"timestamp\":\"2026-09-23T00:00:00.000Z\",\"cwd\":\"/t\"}\n",
                "{\"type\":\"message\",\"id\":\"a\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":100,\"output\":10,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":110,\"cost\":{\"input\":0.0,\"output\":1.0,\"cacheRead\":0.0,\"cacheWrite\":0.0,\"total\":1.0}}}}\n",
                "{\"type\":\"child_usage_attributed\",\"targetId\":\"a\",\"childUsage\":{\"input\":30,\"output\":3,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":33,\"cost\":{\"input\":0.0,\"output\":0.3,\"cacheRead\":0.0,\"cacheWrite\":0.0,\"total\":0.3}},\"aggregateUsage\":{\"input\":130,\"output\":13,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":143,\"cost\":{\"input\":0.0,\"output\":1.3,\"cacheRead\":0.0,\"cacheWrite\":0.0,\"total\":1.3}}}\n",
                "not json at all\n",
            ),
        )
        .unwrap();
        assert_eq!(
            read_own_usage_summary(&path),
            Some(SessionUsageSummary {
                input_tokens: 100,
                output_tokens: 10,
                cost: 1.0
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs a captured session fixture (SAVED_USAGE_FIXTURE)"]
    fn captured_session_summary_matches_the_ts_fold() {
        let Some(path) = std::env::var_os("SAVED_USAGE_FIXTURE") else {
            return;
        };
        let summary = read_own_usage_summary(Path::new(&path));
        assert_eq!(
            summary,
            Some(SessionUsageSummary {
                input_tokens: 1_505_509,
                output_tokens: 14_472,
                cost: 0.0
            })
        );
    }
}
