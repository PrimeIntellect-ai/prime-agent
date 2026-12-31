//! The structural check of a factory JSON spec (machine form, or dag sugar
//! that compiles to it). This is the one validator: harness writes, run
//! starts, the machine library, and `factory import` all ask it. Error
//! sentences render values the way the runtime always printed them (Python
//! `repr`), so they read the same in every surface.

use std::fmt::Write as _;

use serde_json::Value;

use crate::limits::check_spec_limits;

mod dag;
mod validate;

use dag::compile_dag;
use validate::check_machine;

/// Every structural problem of a factory spec, then its numeric limits;
/// empty when the spec is valid.
#[must_use]
pub fn check_spec(spec: &Value) -> Vec<String> {
    let mut errors = check_structure(spec);
    errors.extend(check_spec_limits(spec));
    errors
}

/// The structural rules alone (the form, states, ports, guards, joins).
fn check_structure(spec: &Value) -> Vec<String> {
    let Some(object) = spec.as_object() else {
        return vec!["factory dag must be a JSON object".to_string()];
    };
    let machine_form = object.contains_key("states") || object.contains_key("transitions");
    if machine_form && object.contains_key("nodes") {
        return vec!["pass either dag or machine form, not both".to_string()];
    }
    if machine_form {
        return check_machine(spec);
    }
    match compile_dag(object) {
        Ok(machine) => check_machine(&machine),
        Err(errors) => errors,
    }
}

/// Python's `repr` of a JSON value, the form every error sentence uses.
#[must_use]
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(int), _, _) => int.to_string(),
            (None, Some(int), _) => int.to_string(),
            (_, _, Some(float)) => py_float(float),
            _ => number.to_string(),
        },
        Value::String(text) => py_str(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, item)| format!("{}: {}", py_str(key), py_repr(item)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn py_float(float: f64) -> String {
    let text = format!("{float:?}");
    match text.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => {
            format!("{mantissa}e+{exponent}")
        }
        _ => text,
    }
}

fn py_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests;
