use anyhow::anyhow;
use serde_json::{Map, Value};

use crate::kernel::shared::{FACTIVITY_WATCH_TIMEOUT_MS_CAP, FACTORY_ACTIVITY_ACTIONS};

/// The out-of-band request the bridge sends into the kernel, validated
/// host-side before the frame: one action with its target, the watch
/// bound, and the `node` action's `(entry, instance)` selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactoryActivityRequest {
    pub action: &'static str,
    pub run_id: Option<String>,
    pub spec_id: Option<String>,
    pub timeout_ms: Option<u64>,
    pub selector: Option<(u64, u64)>,
}

impl FactoryActivityRequest {
    /// Parse and validate one daemon command payload. Mirrors the kernel
    /// frame's own validation (the kernel re-validates): a known action,
    /// string targets when present, and a bounded watch timeout.
    ///
    /// # Errors
    ///
    /// Returns an error when the action is unknown, a required target is
    /// missing, `peek` carries a target, the timeout is outside its
    /// bounds, or a `node` selector is malformed or half given.
    pub fn parse(
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
        entry: Option<&Value>,
        instance: Option<&Value>,
    ) -> anyhow::Result<Self> {
        let Some(action) = FACTORY_ACTIVITY_ACTIONS
            .iter()
            .find(|known| **known == action)
            .copied()
        else {
            return Err(anyhow!("unknown factory activity action"));
        };
        if action == "run" && spec_id.is_none_or(|id| id.trim().is_empty()) {
            return Err(anyhow!("factory activity run requires specId"));
        }
        // `library` is the target-free action pair: the list with no
        // target, or one machine's graph payload when `specId` names it
        // (`runId` names a run, which the library never reads).
        // `graph` takes a target optionally; `peek` serves the
        // unscoped list the overview reads and takes none: a targeted
        // peek would answer one snapshot with no `armed` marker — a
        // rehydrated run reading as executing — so the request refuses
        // the target up front (the same rejection the supervisor's
        // `overview` arm applies to its selectors).
        if action == "peek"
            && (run_id.is_some_and(|id| !id.trim().is_empty())
                || spec_id.is_some_and(|id| !id.trim().is_empty()))
        {
            return Err(anyhow!("factory activity peek takes no runId or specId"));
        }
        if !matches!(action, "graph" | "run" | "library" | "peek")
            && run_id.is_none_or(|id| id.trim().is_empty())
        {
            return Err(anyhow!("factory activity {action} requires runId"));
        }
        if action == "node" && spec_id.is_none_or(|id| id.trim().is_empty()) {
            return Err(anyhow!("factory activity node requires specId"));
        }
        if let Some(timeout_ms) = timeout_ms {
            if timeout_ms > FACTIVITY_WATCH_TIMEOUT_MS_CAP {
                return Err(anyhow!(
                    "factory activity timeoutMs must be at most {FACTIVITY_WATCH_TIMEOUT_MS_CAP}"
                ));
            }
        }
        // The `node` selector picks one instance: both values or neither,
        // each a non-negative integer. A malformed value fails here instead
        // of narrowing to `None`, which would select the latest instance.
        let selector = match (action, entry, instance) {
            ("node", Some(entry), Some(instance)) => {
                let entry = entry.as_u64().ok_or_else(|| {
                    anyhow!("factory activity node entry must be a non-negative integer")
                })?;
                let instance = instance.as_u64().ok_or_else(|| {
                    anyhow!("factory activity node instance must be a non-negative integer")
                })?;
                Some((entry, instance))
            }
            ("node", Some(_), None) | ("node", None, Some(_)) => {
                return Err(anyhow!(
                    "factory activity node entry and instance selectors must be provided together"
                ));
            }
            _ => None,
        };
        Ok(Self {
            action,
            run_id: run_id
                .filter(|id| !id.trim().is_empty())
                .map(str::to_string),
            spec_id: spec_id
                .filter(|id| !id.trim().is_empty())
                .map(str::to_string),
            timeout_ms,
            selector,
        })
    }
}

/// The kernel host request that loads a library machine (by `name`) or a
/// machine directory (by `path`) and answers its run spec.
pub const FACTORY_COMPILE_REQUEST_TYPE: &str = "factory.compile";

/// The kernel host request that checks a factory spec (`pa_factory::check_spec`,
/// the one validator) and, when given, a machine name and description; it
/// answers the errors and the `max_transitions` bound a run caps its default
/// at. Harness writes call it synchronously, run starts asynchronously.
pub const FACTORY_VALIDATE_REQUEST_TYPE: &str = "factory.validate";

/// The kernel host request that describes a library machine (by `name`) for
/// the machines page's drill-in: its fields, its declared params, its spec
/// with no params bound, and each state's files.
pub const FACTORY_DESCRIBE_REQUEST_TYPE: &str = "factory.describe";

/// The kernel host request a parent uses to check a python state's
/// returned outputs against the state's contract.
pub const FACTORY_CHECK_REQUEST_TYPE: &str = "factory.check";

/// Where a factory child's accepted outputs live, beside its session file;
/// the parent's executor reads them through the spawn handle's
/// `session_dir`.
pub const FACTORY_OUTPUTS_FILE: &str = "factory-outputs.json";

/// Where a factory child's emitted `file` ports are copied, beside its
/// session file.
pub const FACTORY_FILES_DIR: &str = "factory-files";

pub(super) fn contract_from(value: Option<&Value>) -> anyhow::Result<pa_factory::Contract> {
    let value = value.ok_or_else(|| anyhow!("the factory contract is missing"))?;
    pa_factory::Contract::from_json(value).map_err(|error| anyhow!(error))
}

pub(super) fn outputs_from(
    value: Option<&Value>,
    request: &str,
) -> anyhow::Result<Map<String, Value>> {
    match value {
        Some(Value::Object(outputs)) => Ok(outputs.clone()),
        _ => Err(anyhow!(
            "{request} outputs must be an object of port values"
        )),
    }
}
