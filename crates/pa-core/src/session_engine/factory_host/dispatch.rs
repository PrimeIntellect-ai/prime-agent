use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::anyhow;
use serde_json::{json, Map, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};

use super::wire::{
    contract_from, outputs_from, FACTORY_CHECK_REQUEST_TYPE, FACTORY_COMPILE_REQUEST_TYPE,
    FACTORY_DESCRIBE_REQUEST_TYPE, FACTORY_FILES_DIR, FACTORY_OUTPUTS_FILE,
    FACTORY_VALIDATE_REQUEST_TYPE,
};

/// The machine library's levels in search order: the bundled library
/// (`PRIME_AGENT_MACHINES_DIR`, else the runtime's `src/rlm/machines`, which
/// the kernel venv installs), then `<agent dir>/machines`.
#[must_use]
pub fn machine_library_levels(agent_dir: &Path) -> Vec<pa_factory::Level> {
    let bundled = std::env::var("PRIME_AGENT_MACHINES_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(|dir| crate::kernel::bootstrap::venv::expand_home(dir.trim()))
        .or_else(crate::kernel::bootstrap::venv::bundled_machines_dir);
    let mut levels = Vec::new();
    if let Some(dir) = bundled {
        levels.push(pa_factory::Level {
            source: "repo".to_string(),
            dir,
        });
    }
    levels.push(pa_factory::Level {
        source: "user".to_string(),
        dir: agent_dir.join("machines"),
    });
    levels
}

/// Scan the machine library once (`factory list`, the machines page, run by
/// name). Reads files only; no kernel.
#[must_use]
pub fn machine_library(agent_dir: &Path) -> pa_factory::Library {
    pa_factory::scan_library(&machine_library_levels(agent_dir))
}

/// Register `factory.compile`, `factory.describe` and `factory.validate`, the
/// loaders a session's kernel uses to run and show library machines and to
/// check stored specs.
pub fn register_factory_compile_host_handler(handlers: &mut HostRequestHandlers, agent_dir: &Path) {
    let describe_dir = agent_dir.to_path_buf();
    let agent_dir = agent_dir.to_path_buf();
    handlers.register(
        FACTORY_COMPILE_REQUEST_TYPE,
        host_handler(move |payload| {
            let agent_dir = agent_dir.clone();
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    compile_machine(&payload.data, &machine_library_levels(&agent_dir))
                })
                .await
                .map_err(|error| anyhow!("factory.compile stopped: {error}"))?
            })
        }),
    );
    handlers.register(
        FACTORY_DESCRIBE_REQUEST_TYPE,
        host_handler(move |payload| {
            let agent_dir = describe_dir.clone();
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    describe_machine(&payload.data, &machine_library_levels(&agent_dir))
                })
                .await
                .map_err(|error| anyhow!("factory.describe stopped: {error}"))?
            })
        }),
    );
    handlers.register(
        FACTORY_VALIDATE_REQUEST_TYPE,
        host_handler(|payload| Box::pin(async move { Ok(validate_factory(&payload.data)) })),
    );
}

/// `factory.validate`: the errors of `spec`, then of `name` and
/// `description`, each checked only when present.
fn validate_factory(data: &Value) -> Value {
    let mut errors = data
        .get("spec")
        .map(pa_factory::check_spec)
        .unwrap_or_default();
    if let Some(name) = data.get("name") {
        errors.extend(pa_factory::machine_name_errors(
            name.as_str().unwrap_or_default(),
        ));
    }
    if let Some(description) = data.get("description") {
        errors.extend(pa_factory::machine_description_errors(description.as_str()));
    }
    json!({"errors": errors, "max_transitions": pa_factory::limits::MAX_TRANSITIONS})
}

/// `factory.compile`: `{name}` resolves through the library scan, `{path}`
/// names a machine directory. A directory compiles with `params` bound; a
/// `MACHINE.md` answers its spec as written and takes no params.
pub(super) fn compile_machine(data: &Value, levels: &[pa_factory::Level]) -> anyhow::Result<Value> {
    let params = match data.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => return Err(anyhow!("factory.compile params must be an object")),
    };
    let text = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
    };
    let (dir, kind) = match (text("path"), text("name")) {
        (Some(path), _) => (PathBuf::from(path), pa_factory::MachineKind::Directory),
        (None, Some(name)) => {
            let library = pa_factory::scan_library(levels);
            let machine = library.resolve(name).map_err(|error| anyhow!(error))?;
            (machine.path.clone(), machine.kind)
        }
        (None, None) => {
            return Err(anyhow!(
                "factory.compile requires a library machine name or a machine directory path"
            ))
        }
    };
    if kind == pa_factory::MachineKind::File {
        if !params.is_empty() {
            return Err(anyhow!(
                "params apply to machine directories (machine.toml); {} is a MACHINE.md machine, which takes none",
                dir.display()
            ));
        }
        let machine = pa_factory::read_machine_md(&dir).map_err(|error| anyhow!(error))?;
        return Ok(json!({
            "name": machine.name,
            "version": machine.version,
            "description": machine.description,
            "author": machine.author,
            "spec": machine.spec,
            "path": dir.display().to_string(),
        }));
    }
    let joined = |problems: Vec<pa_factory::Diagnostic>| {
        let lines: Vec<String> = problems.iter().map(ToString::to_string).collect();
        anyhow!("{}: {}", dir.display(), lines.join("; "))
    };
    let machine = pa_factory::load_machine_dir(&dir).map_err(joined)?;
    let spec = pa_factory::compile(&machine, &params).map_err(joined)?;
    Ok(json!({
        "name": machine.name,
        "version": machine.version,
        "description": machine.description,
        "author": machine.author,
        "spec": spec,
        "path": dir.display().to_string(),
    }))
}

/// Register `factory.check`: `{contract, outputs}` answers `{}` when every
/// value fits, else one error naming every wrong field. A python state has
/// no `factory.emit`, so a `file` port is refused: only an agent child's
/// emit copies a file beside the session. It keeps no state, so every
/// session has it.
pub fn register_factory_check_host_handler(handlers: &mut HostRequestHandlers) {
    handlers.register(
        FACTORY_CHECK_REQUEST_TYPE,
        host_handler(|payload| {
            Box::pin(async move {
                let contract = contract_from(payload.data.get("contract"))?;
                let outputs =
                    outputs_from(payload.data.get("outputs"), FACTORY_CHECK_REQUEST_TYPE)?;
                contract
                    .check(&outputs)
                    .map_err(|problems| anyhow!(problems.join("; ")))?;
                if let Some((port, _)) = contract.outputs.iter().find(|(port, slot)| {
                    slot.ty == pa_factory::types::Type::File && outputs.contains_key(port)
                }) {
                    return Err(anyhow!(
                        "{port}: a python state cannot return a file output; a file port needs an agent state's `rlm.factory.emit`, which copies it beside the session"
                    ));
                }
                Ok(json!({}))
            })
        }),
    );
}

/// Register a factory child's `factory.emit` and `factory.inputs`.
///
/// `contract` is the state's contract from the child's create; its
/// `inputs` are the bound input values. `session_dir` holds the
/// accepted-outputs file and the copied file ports. Relative file paths
/// resolve against the emit's own `cwd` (the kernel's current directory
/// at the call), else against `cwd`, the session's. Each emit is all-or-nothing: every value is
/// checked (and every file port found) before anything is written, so a
/// wrong value fails the call with the exact field and the child fixes it
/// in the same turn.
pub fn register_factory_emit_host_handlers(
    contract: Value,
    session_dir: PathBuf,
    cwd: PathBuf,
    handlers: &mut HostRequestHandlers,
) {
    let inputs = contract.get("inputs").cloned().unwrap_or_else(|| json!({}));
    handlers.register(
        "factory.inputs",
        host_handler(move |_payload| {
            let inputs = inputs.clone();
            Box::pin(async move { Ok(json!({ "inputs": inputs })) })
        }),
    );
    handlers.register(
        "factory.emit",
        host_handler(move |payload| {
            let contract = contract.clone();
            let session_dir = session_dir.clone();
            let cwd = cwd.clone();
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    emit_outputs(&contract, &session_dir, &cwd, &payload.data)
                })
                .await
                .map_err(|error| anyhow!("factory.emit stopped: {error}"))?
            })
        }),
    );
}

/// One lock per session dir. A child can run two `factory.emit` calls at
/// the same time (`asyncio.gather`), each in its own blocking thread;
/// without the lock the two read-merge-write passes race and one call
/// loses the ports of the other.
static EMIT_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn emit_lock(session_dir: &Path) -> Arc<Mutex<()>> {
    let registry = EMIT_LOCKS.get_or_init(Mutex::default);
    let mut locks = registry.lock().unwrap_or_else(PoisonError::into_inner);
    locks.entry(session_dir.to_path_buf()).or_default().clone()
}

/// The directories one emit copied its file ports into. Until the outputs
/// file that references them is committed nothing points at them, so a
/// failed emit removes them on drop and leaves no stray copies behind.
struct StagedFiles {
    dirs: Vec<PathBuf>,
    committed: bool,
}

impl Drop for StagedFiles {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for dir in &self.dirs {
            // Best effort: the emit already reports its own error, and an
            // unreferenced copy left behind is never read.
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Check the values, copy the file ports, and merge one emit into the
/// outputs file.
///
/// Each emit copies its file ports under a directory of its own and the
/// outputs file references those copies, so an emit never overwrites a
/// file an earlier emit published. The copies become visible only with
/// the outputs commit: a failed emit leaves the committed outputs and
/// their files as they were, and two concurrent emits never pair one
/// call's values with the other's bytes.
pub(super) fn emit_outputs(
    contract_json: &Value,
    session_dir: &Path,
    cwd: &Path,
    data: &Value,
) -> anyhow::Result<Value> {
    let contract = contract_from(Some(contract_json))?;
    let mut outputs = outputs_from(data.get("outputs"), "factory.emit")?;
    if outputs.is_empty() {
        return Err(anyhow!(
            "factory.emit needs at least one output, like emit(verdict=...)"
        ));
    }
    let mut problems = contract.check(&outputs).err().unwrap_or_default();
    // A file port names a file the child wrote. It must exist now, and
    // downstream states read the copy, not the path of the child.
    let cwd = data
        .get("cwd")
        .and_then(Value::as_str)
        .map_or(cwd, Path::new);
    let emit_id = uuid::Uuid::new_v4().to_string();
    let files_dir = session_dir.join(FACTORY_FILES_DIR);
    let mut copies: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    for (port, value) in &outputs {
        let is_file = contract
            .slot(port)
            .is_some_and(|slot| slot.ty == pa_factory::types::Type::File);
        let Some(path) = value.as_str().filter(|_| is_file) else {
            continue;
        };
        let source = cwd.join(path);
        match std::fs::metadata(&source) {
            Ok(meta) if meta.is_file() => {
                let name = source
                    .file_name()
                    .map_or_else(|| port.clone().into(), ToOwned::to_owned);
                let target = files_dir.join(port).join(&emit_id).join(name);
                copies.push((port.clone(), source, target));
            }
            Ok(_) => problems.push(format!("{port}: {} is not a file", source.display())),
            Err(error) => {
                problems.push(format!("{port}: cannot read {}: {error}", source.display()));
            }
        }
    }
    if !problems.is_empty() {
        return Err(anyhow!(problems.join("; ")));
    }
    let mut staged = StagedFiles {
        dirs: Vec::new(),
        committed: false,
    };
    for (port, source, target) in &copies {
        let dir = files_dir.join(port).join(&emit_id);
        std::fs::create_dir_all(&dir)
            .map_err(|error| anyhow!("{port}: cannot create {}: {error}", dir.display()))?;
        staged.dirs.push(dir);
        std::fs::copy(source, target)
            .map_err(|error| anyhow!("{port}: cannot copy {}: {error}", source.display()))?;
        outputs.insert(port.clone(), json!(target.display().to_string()));
    }
    let outputs_path = session_dir.join(FACTORY_OUTPUTS_FILE);
    let lock = emit_lock(session_dir);
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let mut merged: Map<String, Value> = match std::fs::read(&outputs_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            anyhow!(
                "{FACTORY_OUTPUTS_FILE} is not readable; the ports accepted before were not \
                 reset. Fix or move the file and emit again: {error}"
            )
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(error) => return Err(anyhow!("cannot read {FACTORY_OUTPUTS_FILE}: {error}")),
    };
    // The copies this emit replaces: only a directory this function
    // created (`<files>/<port>/<emit id>`) is ever removed.
    let superseded: Vec<PathBuf> = copies
        .iter()
        .filter_map(|(port, ..)| {
            let dir = Path::new(merged.get(port)?.as_str()?).parent()?;
            (dir.parent() == Some(files_dir.join(port).as_path())).then(|| dir.to_path_buf())
        })
        .collect();
    let accepted: Vec<String> = outputs.keys().cloned().collect();
    merged.extend(outputs);
    std::fs::create_dir_all(session_dir)?;
    let staging = session_dir.join(format!("{FACTORY_OUTPUTS_FILE}.{emit_id}.tmp"));
    std::fs::write(&staging, serde_json::to_vec_pretty(&merged)?)?;
    crate::platform::rename_onto(&staging, &outputs_path)?;
    staged.committed = true;
    for dir in superseded {
        // Best effort: the emit is committed and nothing references the
        // old copy any more.
        let _ = std::fs::remove_dir_all(dir);
    }
    Ok(json!({ "accepted": accepted, "missing": contract.missing(&merged) }))
}

/// `factory.describe`: `{name}` resolves through the library scan. A machine
/// directory answers its spec with no params bound (prompts keep their param
/// placeholders), its declared params, and each state's files with every
/// file's text once; a `MACHINE.md` answers its spec as written and one
/// `MACHINE.md · <state>` file per state naming where its work comes from.
fn describe_machine(data: &Value, levels: &[pa_factory::Level]) -> anyhow::Result<Value> {
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| anyhow!("factory.describe requires a library machine name"))?;
    let library = pa_factory::scan_library(levels);
    let found = library.resolve(name).map_err(|error| anyhow!(error))?;
    if found.kind == pa_factory::MachineKind::File {
        let machine = pa_factory::read_machine_md(&found.path).map_err(|error| anyhow!(error))?;
        let (files, state_files) = machine_md_state_files(&machine.spec);
        return Ok(json!({
            "name": machine.name,
            "version": machine.version,
            "description": machine.description,
            "author": machine.author,
            "spec": machine.spec,
            "params": [],
            "files": files,
            "state_files": state_files,
        }));
    }
    let dir = &found.path;
    let joined = |problems: Vec<pa_factory::Diagnostic>| {
        let lines: Vec<String> = problems.iter().map(ToString::to_string).collect();
        anyhow!("{}: {}", dir.display(), lines.join("; "))
    };
    let machine = pa_factory::load_machine_dir(dir).map_err(joined)?;
    let spec = pa_factory::compile_template(&machine).map_err(joined)?;
    let params: Vec<Value> = machine
        .params
        .iter()
        .map(|param| {
            let mut row = json!({"name": param.name, "type": param.ty.to_string()});
            if let Some(default) = &param.default {
                row["default"] = default.clone();
            }
            if let Some(description) = &param.description {
                row["description"] = json!(description);
            }
            row
        })
        .collect();
    // Each state's files, every file's text once (states share a context
    // file and python modules).
    let state_files = machine.state_files();
    let mut paths: Vec<&String> = state_files.iter().flat_map(|(_, files)| files).collect();
    paths.sort();
    paths.dedup();
    let files: Vec<Value> = paths
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(machine.dir.join(path)).ok()?;
            Some(json!({"path": path, "text": text}))
        })
        .collect();
    let state_files: Vec<Value> = state_files
        .into_iter()
        .map(|(state, paths)| json!({"state": state, "paths": paths}))
        .collect();
    Ok(json!({
        "name": machine.name,
        "version": machine.version,
        "description": machine.description,
        "author": machine.author,
        "spec": spec,
        "params": params,
        "files": files,
        "state_files": state_files,
    }))
}

/// A `MACHINE.md` spec's per-state files: an inline prompt, or a line naming
/// the harness subagent entry or python call that does the state's work.
fn machine_md_state_files(spec: &Value) -> (Vec<Value>, Vec<Value>) {
    let rows = spec
        .get("states")
        .or_else(|| spec.get("nodes"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut files = Vec::new();
    let mut state_files = Vec::new();
    for row in rows {
        let Some(state) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        let text = match (row.get("python"), row.get("subagent")) {
            (Some(Value::Object(python)), _) => format!(
                "Runs {}.{} from the session's working directory.",
                python
                    .get("import")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                python
                    .get("callable")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            (_, Some(Value::Object(subagent))) => subagent
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            (_, Some(Value::String(entry))) => {
                format!("Runs the harness subagent entry '{entry}'; its content is the prompt.")
            }
            _ => continue,
        };
        let path = format!("MACHINE.md \u{b7} {state}");
        files.push(json!({"path": path, "text": text}));
        state_files.push(json!({"state": state, "paths": [path]}));
    }
    (files, state_files)
}
