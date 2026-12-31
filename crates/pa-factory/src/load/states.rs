use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::limits::{FOREACH_MAX, MAX_ENTRIES, MAX_RETRIES};
use crate::machine::{
    Agent, Diagnostic, Foreach, Input, Output, PythonCall, Route, Rubric, RubricRule, State, Work,
};
use crate::types::{self, parse_slot, record_names, Records, Type};

use super::raw::{in_file_order, OneOrMany, RawAgent, RawRole, RawRubric, RawState};
use super::validate::{bounded, duration, policy};
use super::{
    is_identifier, is_state_id, line_suffix, read_text_file, FileSource, Presence, MACHINE_FILE,
};

const LABEL_MAX_CHARS: usize = 64;
const SEVERITIES: [&str; 4] = ["blocker", "major", "minor", "nit"];

/// Python's lowercase keywords: an output name is an `rlm.factory.emit`
/// keyword argument, so it cannot be one of these.
const PYTHON_KEYWORDS: [&str; 32] = [
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda",
    "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
];

/// The value path of a `file` inside a list or a record field of `ty`
/// (`report[]`, `report.findings[].at`), or `None`. The emit copies only a
/// top-level `file` port, so a nested one would reach later states as the
/// child's own path.
fn nested_file(
    ty: &Type,
    records: &Records,
    path: String,
    nested: bool,
    seen: &mut BTreeSet<String>,
) -> Option<String> {
    match ty {
        Type::File => nested.then_some(path),
        Type::List(item) => nested_file(item, records, format!("{path}[]"), true, seen),
        Type::Record(name) if seen.insert(name.clone()) => records
            .fields(name)
            .unwrap_or_default()
            .iter()
            .find_map(|(field, slot)| {
                nested_file(&slot.ty, records, format!("{path}.{field}"), true, seen)
            }),
        _ => None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one pass over a state's keys in declaration order; each arm is a few lines"
)]
pub(super) fn build_state(
    source: FileSource<'_>,
    id: &str,
    raw: RawState,
    roles: &BTreeMap<String, RawRole>,
    records: &Records,
    problems: &mut Vec<Diagnostic>,
) -> Option<State> {
    let at = format!("states.{id}");
    let start = problems.len();
    let mut report = |key: &str, message: String| {
        let path = if key.is_empty() {
            at.clone()
        } else {
            format!("{at}.{key}")
        };
        problems.push(Diagnostic::new(MACHINE_FILE, path, message));
    };
    if !is_state_id(id) {
        report(
            "",
            format!(
                "{id:?} is not a state id: lowercase letters, digits and -, at most 64 characters"
            ),
        );
    }

    let work = match (raw.kind.as_deref(), raw.agent, raw.run) {
        (None, Some(agent), None) => {
            build_agent(source, &at, agent, roles, problems).map(Work::Agent)
        }
        (Some("python"), None, Some(target)) => {
            build_python(source, &at, &target, problems).map(Work::Python)
        }
        (Some("python"), Some(_), _) => {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                &at,
                "a python state has run = \"<file>.py:<function>\", not agent",
            ));
            None
        }
        (Some("python"), None, None) => {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("{at}.run"),
                "a python state needs run = \"nodes/<file>.py:<function>\"",
            ));
            None
        }
        (None, None, _) => {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                &at,
                "a state runs an agent (agent = { prompt = ... }) or Python (kind = \"python\")",
            ));
            None
        }
        (None, Some(_), Some(_)) => {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("{at}.run"),
                "run belongs to python states; this state has agent",
            ));
            None
        }
        (Some(other), _, _) => {
            problems.push(Diagnostic::new(MACHINE_FILE, format!("{at}.kind"), format!("{other:?} is not a state kind: leave kind out for an agent state, or use \"python\"")));
            None
        }
    };

    let mut inputs = Vec::new();
    for (name, from) in in_file_order(raw.inputs) {
        let key = format!("{at}.inputs.{name}");
        if !is_identifier(&name) {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                &key,
                "input names are lowercase identifiers (a-z, 0-9, _)",
            ));
            continue;
        }
        let (reference, optional) = match from.strip_suffix('?') {
            Some(reference) => (reference, true),
            None => (from.as_str(), false),
        };
        match reference.split_once('.') {
            Some((state, port)) if !state.is_empty() && !port.is_empty() && !port.contains('.') => inputs.push(Input {
                name,
                state: state.to_string(),
                port: port.to_string(),
                optional,
            }),
            _ => problems.push(Diagnostic::new(MACHINE_FILE, &key, format!("{from:?} must name a state's output as \"<state>.<port>\" (add ? when optional)"))),
        }
    }

    let mut outputs = Vec::new();
    for (name, text) in in_file_order(raw.outputs) {
        let key = format!("{at}.outputs.{name}");
        if !is_identifier(&name) || PYTHON_KEYWORDS.contains(&name.as_str()) {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                &key,
                "output names are lowercase identifiers (a-z, 0-9, _) and not Python keywords: the child emits each one as a keyword argument",
            ));
            continue;
        }
        match parse_slot(&text) {
            Ok(slot) => {
                if let Some(missing) = record_names(&slot.ty)
                    .into_iter()
                    .find(|name| !records.0.contains_key(*name))
                {
                    problems.push(Diagnostic::new(
                        MACHINE_FILE,
                        &key,
                        format!("unknown type {missing:?}; declare it under [types.{missing}]"),
                    ));
                } else if slot.optional {
                    problems.push(Diagnostic::new(MACHINE_FILE, &key, "optional outputs are not supported yet; every output is required, and the child must emit each one"));
                } else if let Some(path) =
                    nested_file(&slot.ty, records, name.clone(), false, &mut BTreeSet::new())
                {
                    problems.push(Diagnostic::new(MACHINE_FILE, &key, format!("file ports inside a list or a record are not supported yet ({path}); declare each file as a top-level output, which the emit copies")));
                } else if matches!(&work, Some(Work::Python(_))) && slot.ty == Type::File {
                    problems.push(Diagnostic::new(MACHINE_FILE, &key, "a python state cannot return a file output; a file port needs an agent state's `rlm.factory.emit`, which copies it beside the session"));
                } else {
                    outputs.push(Output { name, slot });
                }
            }
            Err(error) => problems.push(Diagnostic::new(MACHINE_FILE, &key, error)),
        }
    }

    let next = match raw.next {
        None => Vec::new(),
        Some(OneOrMany::One(target)) => vec![target],
        Some(OneOrMany::Many(targets)) => targets,
    };
    let route = raw
        .route
        .and_then(|table| build_route(&at, table, problems));
    let max_entries = raw.max_entries.and_then(|value| {
        bounded(
            value,
            1,
            MAX_ENTRIES,
            &format!("{at}.max_entries"),
            problems,
        )
    });
    let retries = raw
        .retries
        .and_then(|value| bounded(value, 0, MAX_RETRIES, &format!("{at}.retries"), problems));
    let budget_ms = raw
        .budget
        .and_then(|text| duration(&text, &format!("{at}.budget"), problems));
    let failure_policy = raw
        .failure_policy
        .and_then(|text| policy(&text, &format!("{at}.failure_policy"), problems));
    let foreach = raw.foreach.and_then(|foreach| {
        bounded(
            foreach.max,
            1,
            FOREACH_MAX,
            &format!("{at}.foreach.max"),
            problems,
        )
        .map(|max| Foreach {
            over: foreach.over,
            max,
        })
    });

    let work = work?;
    (problems.len() == start).then(|| State {
        id: id.to_string(),
        entry: raw.entry,
        work,
        inputs,
        outputs,
        next,
        route,
        join: raw.join,
        max_entries,
        retries,
        budget_ms,
        failure_policy,
        foreach,
        resident: raw.resident,
    })
}

fn build_agent(
    source: FileSource<'_>,
    at: &str,
    raw: RawAgent,
    roles: &BTreeMap<String, RawRole>,
    problems: &mut Vec<Diagnostic>,
) -> Option<Agent> {
    let start = problems.len();
    let (model, thinking) = match (&raw.role, raw.model) {
        (Some(role), None) => match roles.get(role) {
            Some(found) if found.model.trim().is_empty() => {
                problems.push(Diagnostic::new(
                    MACHINE_FILE,
                    format!("roles.{role}.model"),
                    "cannot be empty",
                ));
                (None, None)
            }
            Some(found) => (
                Some(found.model.clone()),
                raw.thinking.or_else(|| found.thinking.clone()),
            ),
            None => {
                let known: Vec<&str> = roles.keys().map(String::as_str).collect();
                problems.push(Diagnostic::new(
                    MACHINE_FILE,
                    format!("{at}.agent.role"),
                    format!(
                        "unknown role {role:?} (declared: {})",
                        if known.is_empty() {
                            "none".to_string()
                        } else {
                            known.join(", ")
                        }
                    ),
                ));
                (None, None)
            }
        },
        (Some(_), Some(_)) => {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("{at}.agent"),
                "name a role or a model, not both",
            ));
            (None, None)
        }
        (None, model) => (model, raw.thinking),
    };
    for (key, value) in [
        ("model", &model),
        ("thinking", &thinking),
        ("name", &raw.name),
    ] {
        if value.as_deref().is_some_and(|text| text.trim().is_empty()) {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("{at}.agent.{key}"),
                "cannot be empty",
            ));
        }
    }
    if let Some(label) = &raw.name {
        if label.chars().count() > LABEL_MAX_CHARS {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                format!("{at}.agent.name"),
                format!("at most {LABEL_MAX_CHARS} characters"),
            ));
        }
    }
    if Path::new(&raw.prompt)
        .extension()
        .is_none_or(|ext| ext != "md")
    {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            format!("{at}.agent.prompt"),
            format!(
                "{:?} must be a Markdown file (prompts/<name>.md)",
                raw.prompt
            ),
        ));
    }
    let prompt = read_text_file(
        source,
        &raw.prompt,
        &format!("{at}.agent.prompt"),
        problems,
        Presence::Required,
    );
    let rubric = raw
        .rubric
        .as_deref()
        .and_then(|file| load_rubric(source, file, &format!("{at}.agent.rubric"), problems));
    let prompt = prompt?;
    (problems.len() == start).then_some(Agent {
        prompt_file: raw.prompt,
        prompt,
        role: raw.role,
        model,
        thinking,
        label: raw.name,
        rubric,
    })
}

fn load_rubric(
    source: FileSource<'_>,
    file: &str,
    at: &str,
    problems: &mut Vec<Diagnostic>,
) -> Option<Rubric> {
    let text = read_text_file(source, file, at, problems, Presence::Required)?;
    let raw: RawRubric = match toml::from_str(&text) {
        Ok(raw) => raw,
        Err(error) => {
            problems.push(Diagnostic::new(
                file,
                "",
                error.message().trim().to_string() + &line_suffix(&text, error.span()),
            ));
            return None;
        }
    };
    if raw.rule.is_empty() {
        problems.push(Diagnostic::new(
            file,
            "",
            "a rubric needs at least one [[rule]]",
        ));
        return None;
    }
    let start = problems.len();
    let mut seen = BTreeSet::new();
    for (index, rule) in raw.rule.iter().enumerate() {
        let key = format!("rule[{index}]");
        let id_ok = rule.id.split('.').all(types::is_word);
        if !id_ok {
            problems.push(Diagnostic::new(
                file,
                format!("{key}.id"),
                format!(
                    "{:?} is not a rule id: dotted lowercase words like tests.unpinned",
                    rule.id
                ),
            ));
        } else if !seen.insert(rule.id.as_str()) {
            problems.push(Diagnostic::new(
                file,
                format!("{key}.id"),
                format!("rule {:?} appears twice", rule.id),
            ));
        }
        if rule.check.trim().is_empty() {
            problems.push(Diagnostic::new(
                file,
                format!("{key}.check"),
                "cannot be empty",
            ));
        }
        if !SEVERITIES.contains(&rule.default.as_str()) {
            problems.push(Diagnostic::new(
                file,
                format!("{key}.default"),
                format!(
                    "{:?} is not a severity: use {}",
                    rule.default,
                    SEVERITIES.join(", ")
                ),
            ));
        }
    }
    (problems.len() == start).then(|| Rubric {
        file: file.to_string(),
        rules: raw
            .rule
            .into_iter()
            .map(|rule| RubricRule {
                id: rule.id,
                check: rule.check,
                default: rule.default,
            })
            .collect(),
    })
}

fn build_python(
    source: FileSource<'_>,
    at: &str,
    target: &str,
    problems: &mut Vec<Diagnostic>,
) -> Option<PythonCall> {
    let key = format!("{at}.run");
    let Some((file, function)) = target.rsplit_once(':') else {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            &key,
            format!("{target:?} must be \"<file>.py:<function>\""),
        ));
        return None;
    };
    if Path::new(file).extension().is_none_or(|ext| ext != "py") || !is_identifier(function) {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            &key,
            format!("{target:?} must be \"<file>.py:<function>\" with a lowercase function name"),
        ));
        return None;
    }
    let stem = Path::new(file)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    if !is_identifier(stem) {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            &key,
            format!("{file:?}: the file name must be an importable module name (a-z, 0-9, _)"),
        ));
        return None;
    }
    let source = read_text_file(source, file, &key, problems, Presence::Required)?;
    let defines = source.lines().any(|line| {
        let line = line.strip_prefix("async ").unwrap_or(line);
        line.strip_prefix("def ")
            .and_then(|rest| rest.strip_prefix(function))
            .is_some_and(|rest| rest.trim_start().starts_with('('))
    });
    if !defines {
        problems.push(Diagnostic::new(
            file,
            "",
            format!("no top-level def {function}(...) in this file"),
        ));
        return None;
    }
    Some(PythonCall {
        file: file.to_string(),
        function: function.to_string(),
    })
}

fn build_route(
    at: &str,
    mut table: BTreeMap<String, String>,
    problems: &mut Vec<Diagnostic>,
) -> Option<Route> {
    let Some(on) = table.remove("on") else {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            format!("{at}.route"),
            "a route needs on = \"<output>\" (or \"<output>.<field>\")",
        ));
        return None;
    };
    let (port, field) = match on.split_once('.') {
        Some((port, field)) => (port.to_string(), Some(field.to_string())),
        None => (on, None),
    };
    if table.is_empty() {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            format!("{at}.route"),
            "a route needs at least one <value> = \"<state>\" arm",
        ));
        return None;
    }
    Some(Route {
        port,
        field,
        arms: table.into_iter().collect(),
    })
}
