use pa_types::ai::{Usage, UsageCost};
use pa_types::session::FileEntry;
use pa_types::JsNumber;
use serde::Deserialize;

use crate::session_engine::model_usage::MODEL_USAGE_CUSTOM_TYPE;

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanUsage {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    cache_read: u64,
    #[serde(default)]
    cache_write: u64,
    #[serde(default)]
    total_tokens: u64,
    #[serde(default)]
    cost: ScanUsageCost,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanUsageCost {
    #[serde(default)]
    input: JsNumber,
    #[serde(default)]
    output: JsNumber,
    #[serde(default)]
    cache_read: JsNumber,
    #[serde(default)]
    cache_write: JsNumber,
    #[serde(default)]
    total: JsNumber,
}

impl From<ScanUsage> for Usage {
    fn from(scan: ScanUsage) -> Usage {
        Usage {
            input: scan.input,
            output: scan.output,
            cache_read: scan.cache_read,
            cache_write: scan.cache_write,
            total_tokens: scan.total_tokens,
            cost: UsageCost {
                input: scan.cost.input,
                output: scan.cost.output,
                cache_read: scan.cost.cache_read,
                cache_write: scan.cost.cache_write,
                total: scan.cost.total,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BilledRow {
    pub usage: Usage,
    pub model: Option<(String, String)>,
}

pub type BilledRowSink = std::sync::Arc<dyn Fn(&BilledRow) + Send + Sync>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BilledRowFields {
    #[serde(default)]
    custom_type: Option<String>,
    #[serde(default)]
    usage: Option<ScanUsage>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    data: Option<ModelUsageData>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelUsageData {
    usage: ScanUsage,
    provider: String,
    model_id: String,
}

fn billed_row(type_: &str, fields: impl FnOnce() -> Option<BilledRowFields>) -> Option<BilledRow> {
    match type_ {
        "compaction" | "branch_summary" => {
            let fields = fields()?;
            Some(BilledRow::new(
                fields.usage?,
                fields.provider.zip(fields.model_id),
            ))
        }
        "custom" => {
            let fields = fields()?;
            if fields.custom_type.as_deref() != Some(MODEL_USAGE_CUSTOM_TYPE) {
                return None;
            }
            let data = fields.data?;
            Some(BilledRow::new(
                data.usage,
                Some((data.provider, data.model_id)),
            ))
        }
        _ => None,
    }
}

impl BilledRow {
    fn new(usage: ScanUsage, model: Option<(String, String)>) -> Self {
        Self {
            usage: usage.into(),
            model: model
                .filter(|(provider, model_id)| !provider.is_empty() && !model_id.is_empty()),
        }
    }
}

#[must_use]
pub fn billed_line(type_: &str, line: &str) -> Option<BilledRow> {
    billed_row(type_, || serde_json::from_str(line).ok())
}

#[must_use]
pub fn billed_fields(type_: &str, fields: &serde_json::Value) -> Option<BilledRow> {
    billed_row(type_, || BilledRowFields::deserialize(fields).ok())
}

#[must_use]
pub fn billed_file_entry(entry: &FileEntry) -> Option<BilledRow> {
    billed_row(super::manager_ext::entry_type(entry), || {
        serde_json::to_value(entry)
            .ok()
            .and_then(|fields| BilledRowFields::deserialize(fields).ok())
    })
}
