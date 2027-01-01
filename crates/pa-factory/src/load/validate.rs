use std::collections::{BTreeMap, BTreeSet};

use crate::duration::parse_duration_ms;
use crate::limits::{MAX_CHILDREN, MAX_PARALLEL, MAX_TRANSITIONS};
use crate::machine::{Diagnostic, FailurePolicy, Param, RunSettings};
use crate::types::{self, parse_slot, parse_type, record_names, Records};

use super::raw::{in_file_order, Ordered, RawParam, RawRun};
use super::{is_identifier, toml_to_json, MACHINE_FILE};

pub(super) fn build_records(
    raw: BTreeMap<String, Ordered<String>>,
    problems: &mut Vec<Diagnostic>,
) -> Records {
    let mut records = Records::default();
    for (name, fields) in raw {
        let at = format!("types.{name}");
        if !types::is_word(&name) || is_builtin_type_name(&name) {
            problems.push(Diagnostic::new(MACHINE_FILE, &at, format!("{name:?} cannot name a record: use a lowercase word that is not a built-in type")));
            continue;
        }
        let mut parsed = Vec::new();
        for (field, text) in in_file_order(fields) {
            if !is_identifier(&field) {
                problems.push(Diagnostic::new(
                    MACHINE_FILE,
                    format!("{at}.{field}"),
                    "field names are lowercase identifiers (a-z, 0-9, _)",
                ));
                continue;
            }
            match parse_slot(&text) {
                Ok(slot) => parsed.push((field, slot)),
                Err(error) => problems.push(Diagnostic::new(
                    MACHINE_FILE,
                    format!("{at}.{field}"),
                    error,
                )),
            }
        }
        if parsed.is_empty() {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                &at,
                "a record needs at least one field",
            ));
        }
        records.0.insert(name, parsed);
    }
    for (name, fields) in &records.0 {
        for (field, slot) in fields {
            for referenced in record_names(&slot.ty) {
                if !records.0.contains_key(referenced) {
                    problems.push(Diagnostic::new(
                        MACHINE_FILE,
                        format!("types.{name}.{field}"),
                        format!(
                            "unknown type {referenced:?}; declare it under [types.{referenced}]"
                        ),
                    ));
                }
            }
        }
        if refers_to(&records, name, name, &mut BTreeSet::new()) {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("types.{name}"),
                "a record cannot contain itself, directly or through another record",
            ));
        }
    }
    records
}

fn is_builtin_type_name(name: &str) -> bool {
    matches!(
        name,
        "text" | "int" | "float" | "bool" | "file" | "json" | "enum" | "list"
    )
}

fn refers_to(records: &Records, from: &str, target: &str, seen: &mut BTreeSet<String>) -> bool {
    if !seen.insert(from.to_string()) {
        return false;
    }
    records
        .fields(from)
        .unwrap_or_default()
        .iter()
        .any(|(_, slot)| {
            record_names(&slot.ty)
                .into_iter()
                .any(|name| name == target || refers_to(records, name, target, seen))
        })
}

pub(super) fn build_params(
    raw: Ordered<RawParam>,
    records: &Records,
    problems: &mut Vec<Diagnostic>,
) -> Vec<Param> {
    let mut params = Vec::new();
    for (name, param) in in_file_order(raw) {
        let at = format!("params.{name}");
        if !is_identifier(&name) {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                &at,
                "param names are lowercase identifiers (a-z, 0-9, _)",
            ));
            continue;
        }
        let ty = match parse_type(&param.ty) {
            Ok(ty) => ty,
            Err(error) => {
                problems.push(Diagnostic::new(MACHINE_FILE, format!("{at}.type"), error));
                continue;
            }
        };
        if let Some(missing) = record_names(&ty)
            .into_iter()
            .find(|name| !records.0.contains_key(*name))
        {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("{at}.type"),
                format!("unknown type {missing:?}"),
            ));
            continue;
        }
        let default = param.default.map(|value| {
            let json = toml_to_json(value);
            if let Err(error) = types::check_value(&ty, &json, records, &format!("{at}.default")) {
                problems.push(Diagnostic::new(MACHINE_FILE, "", error));
            }
            json
        });
        params.push(Param {
            name,
            ty,
            default,
            description: param.description,
        });
    }
    params
}

pub(super) fn build_run(raw: RawRun, problems: &mut Vec<Diagnostic>) -> RunSettings {
    RunSettings {
        budget_ms: raw
            .budget
            .and_then(|text| duration(&text, "run.budget", problems)),
        max_parallel: raw
            .max_parallel
            .and_then(|value| bounded(value, 1, MAX_PARALLEL, "run.max_parallel", problems)),
        max_children: raw
            .max_children
            .and_then(|value| bounded(value, 1, MAX_CHILDREN, "run.max_children", problems)),
        max_transitions: raw
            .max_transitions
            .and_then(|value| bounded(value, 1, MAX_TRANSITIONS, "run.max_transitions", problems)),
        failure_policy: raw
            .failure_policy
            .and_then(|text| policy(&text, "run.failure_policy", problems)),
    }
}

pub(super) fn duration(text: &str, at: &str, problems: &mut Vec<Diagnostic>) -> Option<u64> {
    parse_duration_ms(text)
        .map_err(|error| problems.push(Diagnostic::new(MACHINE_FILE, at, error)))
        .ok()
}

pub(super) fn bounded(
    value: i64,
    low: i64,
    high: i64,
    at: &str,
    problems: &mut Vec<Diagnostic>,
) -> Option<u64> {
    if (low..=high).contains(&value) {
        u64::try_from(value).ok()
    } else {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            at,
            format!("must be {low} to {high}, got {value}"),
        ));
        None
    }
}

pub(super) fn policy(
    text: &str,
    at: &str,
    problems: &mut Vec<Diagnostic>,
) -> Option<FailurePolicy> {
    let parsed = FailurePolicy::parse(text);
    if parsed.is_none() {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            at,
            format!(
                "{text:?} is not a failure policy: use {}",
                FailurePolicy::NAMES.join(", ")
            ),
        ));
    }
    parsed
}
