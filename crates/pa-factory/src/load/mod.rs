//! Read a machine directory into a [`Machine`].
//!
//! Loading parses `machine.toml`, reads every file it names, and checks each
//! state on its own. [`crate::graph`] then checks how the states fit
//! together. Both collect every problem instead of stopping at the first,
//! so one `factory validate` run lists everything to fix.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::limits::MAX_STATES;
use crate::machine::{Diagnostic, Machine, Route, State, FORMAT_VERSION};
use crate::types::{self, Records, Slot, Type};

mod raw;
mod states;
mod validate;

use raw::{in_file_order, RawMachine};
use states::build_state;
use validate::{build_params, build_records, build_run};

pub const MACHINE_FILE: &str = "machine.toml";
pub const CONTEXT_FILE: &str = "prompts/_context.md";

#[derive(Clone, Copy)]
enum FileSource<'a> {
    Disk(&'a Path),
    Memory(&'a BTreeMap<&'a str, &'a str>),
}

impl FileSource<'_> {
    fn machine_dir(self) -> PathBuf {
        match self {
            Self::Disk(dir) => dir.to_path_buf(),
            Self::Memory(_) => PathBuf::new(),
        }
    }
}

/// Load and check one machine directory.
///
/// # Errors
/// Returns every problem found, in file order.
pub fn load_machine_dir(dir: &Path) -> Result<Machine, Vec<Diagnostic>> {
    let text = std::fs::read_to_string(dir.join(MACHINE_FILE)).map_err(|error| {
        vec![Diagnostic::new(
            MACHINE_FILE,
            "",
            format!("cannot read {}: {error}", dir.join(MACHINE_FILE).display()),
        )]
    })?;
    let machine = parse_machine(FileSource::Disk(dir), &text)?;
    let problems = crate::graph::check(&machine);
    if problems.is_empty() {
        Ok(machine)
    } else {
        Err(problems)
    }
}

/// Load and check an in-memory converted machine directory before writing it.
pub(crate) fn load_machine_files(
    files: &[crate::convert::DirFile],
) -> Result<Machine, Vec<Diagnostic>> {
    let map: BTreeMap<&str, &str> = files
        .iter()
        .map(|file| (file.path.as_str(), file.content.as_str()))
        .collect();
    let text = map.get(MACHINE_FILE).copied().ok_or_else(|| {
        vec![Diagnostic::new(
            MACHINE_FILE,
            "",
            format!("missing {MACHINE_FILE}"),
        )]
    })?;
    let machine = parse_machine(FileSource::Memory(&map), text)?;
    let problems = crate::graph::check(&machine);
    if problems.is_empty() {
        Ok(machine)
    } else {
        Err(problems)
    }
}

fn parse_machine(source: FileSource<'_>, text: &str) -> Result<Machine, Vec<Diagnostic>> {
    let syntax = |error: toml::de::Error| {
        vec![Diagnostic::new(
            MACHINE_FILE,
            "",
            error.message().trim().to_string() + &line_suffix(text, error.span()),
        )]
    };
    let table: toml::Table = toml::from_str(text).map_err(syntax)?;
    match table.get("format") {
        Some(toml::Value::Integer(FORMAT_VERSION)) => {}
        Some(toml::Value::Integer(newer)) if *newer > FORMAT_VERSION => {
            return Err(vec![Diagnostic::new(
                MACHINE_FILE,
                "format",
                format!(
                    "format {newer} is newer than this Prime Agent reads (format {FORMAT_VERSION}); update Prime Agent"
                ),
            )]);
        }
        Some(other) => {
            return Err(vec![Diagnostic::new(
                MACHINE_FILE,
                "format",
                format!("expected format = {FORMAT_VERSION}, got {other}"),
            )]);
        }
        None => {
            return Err(vec![Diagnostic::new(
                MACHINE_FILE,
                "format",
                format!("missing; the first line of machine.toml is format = {FORMAT_VERSION}"),
            )]);
        }
    }
    let raw: RawMachine = toml::from_str(text).map_err(syntax)?;
    let mut problems = Vec::new();
    let machine = build_machine(source, raw, &mut problems);
    if problems.is_empty() {
        Ok(machine)
    } else {
        Err(problems)
    }
}

pub(super) fn line_suffix(text: &str, span: Option<std::ops::Range<usize>>) -> String {
    span.map_or_else(String::new, |span| {
        let line = text[..span.start.min(text.len())].matches('\n').count() + 1;
        format!(" (line {line})")
    })
}

fn build_machine(
    source: FileSource<'_>,
    raw: RawMachine,
    problems: &mut Vec<Diagnostic>,
) -> Machine {
    let mut report =
        |at: &str, message: String| problems.push(Diagnostic::new(MACHINE_FILE, at, message));
    if !is_machine_name(&raw.name) {
        report(
            "name",
            format!(
                "{:?} is not a machine name: lowercase letters, digits and -, at most 64 characters",
                raw.name
            ),
        );
    }
    let version = u64::try_from(raw.version)
        .ok()
        .filter(|v| *v >= 1)
        .unwrap_or_else(|| {
            report(
                "version",
                format!("must be a positive integer, got {}", raw.version),
            );
            1
        });
    if raw.description.trim().is_empty() {
        report("description", "cannot be empty".to_string());
    }

    let records = build_records(raw.types, problems);
    let params = build_params(raw.params, &records, problems);
    let run = build_run(raw.run, problems);
    let roles = raw.roles;
    let context = read_text_file(source, CONTEXT_FILE, "", problems, Presence::Optional);

    let mut states = Vec::new();
    let raw_states = in_file_order(raw.states);
    if raw_states.is_empty() {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            "states",
            "a machine needs at least one state",
        ));
    }
    if raw_states.len() > MAX_STATES {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            "states",
            format!("at most {MAX_STATES} states, got {}", raw_states.len()),
        ));
    }
    for (id, raw_state) in raw_states {
        if let Some(state) = build_state(source, &id, raw_state, &roles, &records, problems) {
            states.push(state);
        }
    }
    Machine {
        dir: source.machine_dir(),
        name: raw.name,
        version,
        description: raw.description,
        author: raw.author,
        params,
        run,
        records,
        context,
        states,
    }
}

pub(crate) fn is_machine_name(text: &str) -> bool {
    crate::library::machine_name_errors(text).is_empty()
}

pub(crate) fn is_state_id(text: &str) -> bool {
    text.len() <= 64 && types::is_word(text) && !text.contains('_')
}

/// A name usable as a Python identifier and a prompt placeholder.
pub(crate) fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

pub(crate) fn toml_to_json(value: toml::Value) -> Value {
    match value {
        toml::Value::String(text) => Value::String(text),
        toml::Value::Integer(number) => Value::from(number),
        toml::Value::Float(number) => Value::from(number),
        toml::Value::Boolean(flag) => Value::Bool(flag),
        toml::Value::Datetime(datetime) => Value::String(datetime.to_string()),
        toml::Value::Array(items) => Value::Array(items.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => Value::Object(
            table
                .into_iter()
                .map(|(key, value)| (key, toml_to_json(value)))
                .collect(),
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Presence {
    Required,
    Optional,
}

/// Read a UTF-8 file the machine names. The path stays inside the dir.
fn read_text_file(
    source: FileSource<'_>,
    relative: &str,
    at: &str,
    problems: &mut Vec<Diagnostic>,
    presence: Presence,
) -> Option<String> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        problems.push(Diagnostic::new(
            MACHINE_FILE,
            at,
            format!("{relative:?} must be a relative path inside the machine directory"),
        ));
        return None;
    }
    let dir = match source {
        FileSource::Disk(dir) => dir,
        FileSource::Memory(files) => {
            return match files.get(relative).copied() {
                Some(text) if text.trim().is_empty() => {
                    problems.push(Diagnostic::new(relative, "", "the file is empty"));
                    None
                }
                Some(text) => Some(text.to_string()),
                None if presence == Presence::Optional => None,
                None => {
                    problems.push(Diagnostic::new(
                        MACHINE_FILE,
                        at,
                        format!("cannot read {relative}: file not found"),
                    ));
                    None
                }
            };
        }
    };
    let full = dir.join(path);
    // A relative in-dir path can still leave the dir through a symlink
    // (`prompts/a.md -> /tmp/secret`), which would put outside content into
    // a child prompt. An existing file must canonicalize under the machine
    // dir; a missing one falls through to the read below, which reports it.
    if let (Ok(dir_canonical), Ok(full_canonical)) = (dir.canonicalize(), full.canonicalize()) {
        if !full_canonical.starts_with(&dir_canonical) {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                at,
                format!(
                    "{relative:?} escapes the machine directory (a symlink pointing outside it)"
                ),
            ));
            return None;
        }
    }
    match std::fs::read(&full) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) if text.trim().is_empty() => {
                problems.push(Diagnostic::new(relative, "", "the file is empty"));
                None
            }
            Ok(text) => Some(text),
            Err(_) => {
                problems.push(Diagnostic::new(relative, "", "not valid UTF-8"));
                None
            }
        },
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && presence == Presence::Optional =>
        {
            None
        }
        Err(error) => {
            problems.push(Diagnostic::new(
                MACHINE_FILE,
                at,
                format!("cannot read {relative}: {error}"),
            ));
            None
        }
    }
}

/// The slot a route switches on, when it names a real output (and field).
pub(crate) fn routed_slot<'a>(
    state: &'a State,
    route: &Route,
    records: &'a Records,
) -> Result<&'a Slot, String> {
    let output = state
        .output(&route.port)
        .ok_or_else(|| format!("route on {:?}: this state has no such output", route.port))?;
    let Some(field) = &route.field else {
        return Ok(&output.slot);
    };
    let Type::Record(record) = &output.slot.ty else {
        return Err(format!(
            "route on {}.{field}: {} is not a record",
            route.port, route.port
        ));
    };
    records
        .fields(record)
        .and_then(|fields| fields.iter().find(|(name, _)| name == field))
        .map(|(_, slot)| slot)
        .ok_or_else(|| {
            format!(
                "route on {}.{field}: a {record} has no field {field:?}",
                route.port
            )
        })
}

#[cfg(test)]
pub(crate) mod tests;
