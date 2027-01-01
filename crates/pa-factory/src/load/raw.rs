use std::collections::BTreeMap;

use serde::Deserialize;
use toml::Spanned;

/// Entries of a TOML table in the order the file wrote them.
///
/// The workspace's `toml` keeps tables sorted, so order comes from the
/// keys' spans.
pub(super) type Ordered<V> = BTreeMap<Spanned<String>, V>;

pub(super) fn in_file_order<V>(table: Ordered<V>) -> Vec<(String, V)> {
    let mut entries: Vec<(Spanned<String>, V)> = table.into_iter().collect();
    entries.sort_by_key(|(key, _)| key.span().start);
    entries
        .into_iter()
        .map(|(key, value)| (key.into_inner(), value))
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawMachine {
    #[expect(dead_code, reason = "read and checked before this struct parses")]
    format: i64,
    pub(super) name: String,
    pub(super) version: i64,
    pub(super) description: String,
    pub(super) author: Option<String>,
    #[serde(default)]
    pub(super) params: Ordered<RawParam>,
    #[serde(default)]
    pub(super) run: RawRun,
    #[serde(default)]
    pub(super) roles: BTreeMap<String, RawRole>,
    #[serde(default)]
    pub(super) types: BTreeMap<String, Ordered<String>>,
    #[serde(default)]
    pub(super) states: Ordered<RawState>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawParam {
    #[serde(rename = "type")]
    pub(super) ty: String,
    pub(super) default: Option<toml::Value>,
    pub(super) description: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRun {
    pub(super) budget: Option<String>,
    pub(super) max_parallel: Option<i64>,
    pub(super) max_children: Option<i64>,
    pub(super) max_transitions: Option<i64>,
    pub(super) failure_policy: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRole {
    pub(super) model: String,
    pub(super) thinking: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawState {
    #[serde(default)]
    pub(super) entry: bool,
    pub(super) kind: Option<String>,
    pub(super) agent: Option<RawAgent>,
    pub(super) run: Option<String>,
    #[serde(default)]
    pub(super) inputs: Ordered<String>,
    #[serde(default)]
    pub(super) outputs: Ordered<String>,
    pub(super) next: Option<OneOrMany>,
    pub(super) route: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(super) join: Vec<String>,
    pub(super) max_entries: Option<i64>,
    pub(super) retries: Option<i64>,
    pub(super) budget: Option<String>,
    pub(super) failure_policy: Option<String>,
    pub(super) foreach: Option<RawForeach>,
    #[serde(default)]
    pub(super) resident: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawAgent {
    pub(super) prompt: String,
    pub(super) role: Option<String>,
    pub(super) model: Option<String>,
    pub(super) thinking: Option<String>,
    pub(super) name: Option<String>,
    pub(super) rubric: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawForeach {
    pub(super) over: String,
    pub(super) max: i64,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRubric {
    #[serde(default)]
    pub(super) rule: Vec<RawRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRule {
    pub(super) id: String,
    pub(super) check: String,
    pub(super) default: String,
}
