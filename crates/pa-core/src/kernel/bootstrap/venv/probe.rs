//! The runtime-ready probe concern: the two-layer memo (in-process map + the cross-process on-disk
//! verdict) that skips re-probing a venv nobody damaged.

use super::{
    collect_python_files, Digest, HashMap, KernelPythonSkill, Mutex, Path, PathBuf, Stdio,
    DEFAULT_RLM_EXTRA_PACKAGES,
};

fn python_imports(python: &str, module_name: &str) -> bool {
    run_quiet(python, &["-c", &format!("import {module_name}")]).unwrap_or(false)
}

/// Whether the command exited successfully; `Err` when it could not be
/// started at all, e.g. an interpreter this user may not execute.
fn run_quiet(command: &str, args: &[&str]) -> std::io::Result<bool> {
    let mut child = std::process::Command::new(command);
    child
        // Never let the repository cwd shadow the installed runtime during a
        // readiness probe.
        .arg("-P")
        .arg("-s")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    child
        .env_clear()
        .envs(crate::kernel::python_env::inherited_python_env());
    // Hidden window on Windows (TS `spawnHidden`).
    crate::platform::process::set_no_window(&mut child);
    if cfg!(windows) {
        child.env("PYTHONUTF8", "1");
    }
    Ok(child.status()?.success())
}

#[cfg(all(test, unix))]
mod safe_path_tests {
    use super::python_imports;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn readiness_probe_does_not_import_a_module_from_the_project_cwd() {
        let Some(python) = ["python3.11", "python3"].into_iter().find(|python| {
            std::process::Command::new(python)
                .args(["-P", "-c", "pass"])
                .status()
                .is_ok_and(|status| status.success())
        }) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("repository-module-ran");
        std::fs::write(
            dir.path().join("rlm.py"),
            format!("open({marker:?}, 'w').close()\n"),
        )
        .unwrap();
        let interpreter = dir.path().join("project-python");
        let project = dir.path();
        std::fs::write(
            &interpreter,
            format!("#!/bin/sh\ncd {project:?}\nexec {python:?} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _ = python_imports(interpreter.to_str().unwrap(), "rlm");
        assert!(
            !marker.exists(),
            "repository module ran during readiness probe"
        );
    }
}

/// The runtime-ready assertion from the TS product: a current
/// prime-agent-runtime with the callable RLM surface, harness CRUD, bash
/// handles, and protocol version 3.
const RUNTIME_READY_CHECK: &str = "import inspect; import rlm; from rlm import McpIntegration; import rlm.mcp as mcp; from rlm.harness import HarnessEntry; _harness_methods = ['create_memory', 'update_memory', 'delete_memory', 'create_skill', 'update_skill', 'delete_skill', 'create_subagent', 'update_subagent', 'delete_subagent', 'create_prompt_note', 'update_prompt_note', 'delete_prompt_note', 'record_refinement']; _mcp_discovery_methods = ['list_plugins', 'search_plugins', 'list_connections', 'search_tools', 'describe_tool']; assert callable(mcp.list_tools); assert callable(mcp.call_tool); assert all(callable(getattr(mcp, _m, None)) for _m in _mcp_discovery_methods), \"rlm.mcp is missing MCP discovery methods (list_plugins, search_plugins, list_connections, search_tools, describe_tool); the kernel venv needs a current prime-agent-runtime\"; assert callable(rlm.spawn); assert hasattr(rlm, 'rlm'); assert callable(rlm.rlm.spawn); assert inspect.signature(rlm.spawn).parameters['name'].default is inspect.Parameter.empty; assert not hasattr(rlm, 'run'); assert not hasattr(rlm.rlm, 'run'); assert callable(rlm.end_turn); assert callable(rlm.rlm.end_turn); assert callable(rlm.host_request); assert callable(rlm.find_models); assert callable(rlm.rlm.find_models); assert callable(rlm.create_session); assert callable(rlm.rlm.create_session); assert callable(rlm.progress_note); assert callable(rlm.rlm.progress_note); assert callable(rlm.rename); assert callable(rlm.rlm.rename); assert hasattr(rlm, 'harness'); assert hasattr(rlm, 'get_harness_state'); assert hasattr(rlm.rlm, 'harness'); assert hasattr(rlm.rlm, 'get_harness_state'); assert all(callable(getattr(_harness, _method, None)) for _harness in (rlm.harness, rlm.rlm.harness) for _method in _harness_methods); assert 'reference' in HarnessEntry.__dataclass_fields__; assert 'scope' in HarnessEntry.__dataclass_fields__; assert 'reference' in inspect.signature(rlm.harness.create_skill).parameters; assert 'reference' in inspect.signature(rlm.harness.update_skill).parameters; assert 'global_' in inspect.signature(rlm.harness.create_memory).parameters; assert 'global_' in inspect.signature(rlm.get_harness_state).parameters; assert not hasattr(rlm, 'background'); assert not hasattr(rlm.rlm, 'background'); from rlm.bash import BashHandle, BashResult; assert callable(rlm.bash); assert list(inspect.signature(rlm.bash).parameters) == ['command', 'persistent', 'unknown']; assert callable(rlm.persistent_shells); assert callable(rlm._set_completion_notices_wired); assert all(callable(getattr(BashHandle, _m, None)) for _m in ('tail', 'output', 'poll', 'kill')); assert {'exit_code', 'output', 'duration'} <= set(BashResult.__dataclass_fields__); import rlm.repl as _repl; assert callable(_repl.main); assert callable(_repl.emit); assert callable(_repl.host_request); assert callable(_repl.is_active); assert _repl.PROTOCOL_VERSION == 3; assert callable(rlm.emit); assert not hasattr(rlm, 'HOST_COMM_TARGET'); assert not hasattr(mcp, 'install_shutdown_hook')";

pub(crate) fn has_prime_agent_runtime(python: &str) -> std::io::Result<bool> {
    run_quiet(python, &["-c", RUNTIME_READY_CHECK])
}

pub(crate) fn missing_rlm_extra_import_labels(python: &str) -> Vec<&'static str> {
    DEFAULT_RLM_EXTRA_PACKAGES
        .iter()
        .filter(|(_, import, _)| !python_imports(python, import))
        .map(|(_, _, label)| *label)
        .collect()
}

fn python_imports_skill(python: &str, skill: &KernelPythonSkill) -> bool {
    const SKILL_PROBE: &str = r"
import importlib, importlib.util, os, sys
name, selected_init = sys.argv[1], sys.argv[2]
selected_real = os.path.realpath(selected_init)
try:
    existing_spec = importlib.util.find_spec(name)
except Exception:
    existing_spec = None
if existing_spec is not None and existing_spec.origin and os.path.realpath(existing_spec.origin) == selected_real:
    importlib.import_module(name)
else:
    spec = importlib.util.spec_from_file_location(
        name,
        selected_init,
        submodule_search_locations=[os.path.dirname(selected_init)],
    )
    if spec is None or spec.loader is None:
        raise ImportError(selected_init)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
";
    let selected_init = skill
        .package_path
        .join("src")
        .join(&skill.import_name)
        .join("__init__.py");
    if !selected_init.is_file() {
        return python_imports(python, &skill.import_name);
    }
    let selected_init = selected_init.to_string_lossy();
    run_quiet(
        python,
        &["-c", SKILL_PROBE, &skill.import_name, &selected_init],
    )
    .unwrap_or(false)
}

pub(crate) fn missing_python_skill_import_labels(
    python: &str,
    python_skills: &[KernelPythonSkill],
) -> Vec<String> {
    python_skills
        .iter()
        .filter(|skill| !python_imports_skill(python, skill))
        .map(|skill| format!("{} ({})", skill.name, skill.import_name))
        .collect()
}

#[cfg(all(test, unix))]
mod skill_probe_tests {
    use super::{
        missing_python_skill_import_labels, python_imports, python_imports_skill,
        KernelPythonSkill, Path,
    };
    use std::os::unix::fs::PermissionsExt;

    fn python_with_site_dir(dir: &Path, site: &Path) -> Option<String> {
        let python = ["python3.11", "python3"].into_iter().find(|python| {
            std::process::Command::new(python)
                .args(["-P", "-s", "-c", "pass"])
                .status()
                .is_ok_and(|status| status.success())
        })?;
        let interpreter = dir.join("python-with-site");
        std::fs::write(
            &interpreter,
            format!(
                "#!/bin/sh\nPYTHONPATH=\"{}\" exec {python} \"$@\"\n",
                site.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();
        Some(interpreter.to_string_lossy().into_owned())
    }

    #[test]
    fn skill_probe_binds_to_selected_source_over_broken_or_absent_homonym() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        std::fs::create_dir_all(site.join("homonym")).unwrap();
        std::fs::write(
            site.join("homonym/__init__.py"),
            "raise RuntimeError('broken installed homonym')\n",
        )
        .unwrap();
        let Some(python) = python_with_site_dir(dir.path(), &site) else {
            return;
        };
        assert!(!python_imports(&python, "homonym"));
        assert!(!python_imports(&python, "only_selected"));

        let selected_dir = dir.path().join("selected-skill");
        std::fs::create_dir_all(selected_dir.join("src/homonym")).unwrap();
        std::fs::write(
            selected_dir.join("src/homonym/helper.py"),
            "VALUE = 'selected-source'\n",
        )
        .unwrap();
        std::fs::write(
            selected_dir.join("src/homonym/__init__.py"),
            "from .helper import VALUE\nassert VALUE == 'selected-source'\n",
        )
        .unwrap();

        let uninstalled_dir = dir.path().join("uninstalled-skill");
        std::fs::create_dir_all(uninstalled_dir.join("src/only_selected")).unwrap();
        std::fs::write(
            uninstalled_dir.join("src/only_selected/__init__.py"),
            "VALUE = 'local-only'\n",
        )
        .unwrap();

        let skills = vec![
            KernelPythonSkill {
                name: "homonym".into(),
                import_name: "homonym".into(),
                package_path: selected_dir.clone(),
                pyproject_path: selected_dir.join("pyproject.toml"),
            },
            KernelPythonSkill {
                name: "only-selected".into(),
                import_name: "only_selected".into(),
                package_path: uninstalled_dir.clone(),
                pyproject_path: uninstalled_dir.join("pyproject.toml"),
            },
        ];
        assert!(python_imports_skill(&python, &skills[0]));
        assert!(python_imports_skill(&python, &skills[1]));
        assert!(missing_python_skill_import_labels(&python, &skills).is_empty());
    }

    #[test]
    fn skill_probe_reports_broken_selected_source_instead_of_falling_back_to_homonym() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        std::fs::create_dir_all(site.join("homonym")).unwrap();
        std::fs::write(
            site.join("homonym/__init__.py"),
            "def run():\n    return 'installed-homonym'\n",
        )
        .unwrap();
        let Some(python) = python_with_site_dir(dir.path(), &site) else {
            return;
        };
        assert!(python_imports(&python, "homonym"));

        let broken_dir = dir.path().join("broken-skill");
        std::fs::create_dir_all(broken_dir.join("src/homonym")).unwrap();
        std::fs::write(
            broken_dir.join("src/homonym/__init__.py"),
            "import _nonexistent_dep_t0112\n",
        )
        .unwrap();

        let broken_skill = KernelPythonSkill {
            name: "homonym".into(),
            import_name: "homonym".into(),
            package_path: broken_dir.clone(),
            pyproject_path: broken_dir.join("pyproject.toml"),
        };
        assert!(!python_imports_skill(&python, &broken_skill));
        assert_eq!(
            missing_python_skill_import_labels(&python, &[broken_skill]),
            vec!["homonym (homonym)".to_string()]
        );

        let no_source_skill = KernelPythonSkill {
            name: "homonym".into(),
            import_name: "homonym".into(),
            package_path: dir.path().join("no-source"),
            pyproject_path: dir.path().join("no-source/pyproject.toml"),
        };
        assert!(python_imports_skill(&python, &no_source_skill));
        assert!(missing_python_skill_import_labels(&python, &[no_source_skill]).is_empty());
    }
}

/// Process-global memo of a successful runtime-ready probe, tiered above the cross-process on-disk
/// memo ([`super::super::disk_memo`]): the probe is a full interpreter start. Memoized on success
/// only: the key carries every input the probe observes; a failed kernel start drops both layers
/// ([`invalidate_runtime_probe_cache`]).
static RUNTIME_PROBE_MEMO: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);

pub(super) fn lock_probe_memo() -> std::sync::MutexGuard<'static, Option<HashMap<String, PathBuf>>>
{
    RUNTIME_PROBE_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Identity of the runtime as installed in the venv: the interpreter binary's stat plus a content
/// hash of the installed `rlm` package tree. Out-of-band damage changes this identity, so a
/// memoized probe result can never mask a mutated install.
pub(super) fn installed_runtime_identity(python: &Path, venv: &Path) -> String {
    let mut hasher = sha2::Sha256::new();
    match std::fs::metadata(python) {
        Ok(meta) => {
            let modified = meta
                .modified()
                .map_or_else(|_| "no-mtime".to_string(), |time| format!("{time:?}"));
            hasher.update(format!("py:{}:{}:{modified}", python.display(), meta.len()).as_bytes());
        }
        Err(error) => hasher.update(format!("py-error:{}:{error}", python.display()).as_bytes()),
    }
    for package in ["rlm", "dill"] {
        match installed_package_dir(venv, package) {
            Some(dir) => match hash_python_tree(&dir) {
                Ok(hash) => hasher.update(format!("{package}:{hash}").as_bytes()),
                Err(error) => hasher.update(format!("{package}-error:{error}").as_bytes()),
            },
            None => hasher.update(format!("{package}-missing").as_bytes()),
        }
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// The installed `rlm` package under the venv's site-packages: the Windows layout
/// `<venv>/Lib/site-packages/rlm` (no python-version layer) or the Unix layout
/// `<venv>/lib/python*/site-packages/rlm`.
#[cfg(test)]
pub(super) fn installed_rlm_dir(venv: &Path) -> Option<PathBuf> {
    installed_package_dir(venv, "rlm")
}

pub(super) fn installed_package_dir(venv: &Path, package: &str) -> Option<PathBuf> {
    let lib = venv.join("lib");
    let windows_layout = lib.join("site-packages").join(package);
    if windows_layout.is_dir() {
        return Some(windows_layout);
    }
    let entries = std::fs::read_dir(&lib).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if !entry.file_name().to_string_lossy().starts_with("python") {
            continue;
        }
        let installed = entry.path().join("site-packages").join(package);
        if installed.is_dir() {
            return Some(installed);
        }
    }
    None
}

/// Content hash of a python tree: every `.py` file's relative path and
/// bytes, in sorted order (same witness shape as `hash_runtime_source`).
fn hash_python_tree(dir: &Path) -> anyhow::Result<String> {
    let mut files = Vec::new();
    collect_python_files(dir, &mut files)?;
    files.sort();
    let mut hasher = sha2::Sha256::new();
    for file in &files {
        let relative = file.strip_prefix(dir)?;
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(&std::fs::read(file)?);
        hasher.update([0]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// The memo key: every input the runtime-ready probe observes.
pub(super) fn runtime_probe_key(
    python: &str,
    runtime_identity: &str,
    version_raw: &str,
    installed_identity: &str,
) -> String {
    format!(
        "{python}\u{0}{runtime_identity}\u{0}{installed_identity}\u{0}sha256:{}",
        hex::encode(sha2::Sha256::digest(version_raw.as_bytes()))
    )
}

/// The runtime-ready check, memoized on success across two layers: the process-global map first,
/// then the on-disk cross-process memo. `version_raw` is the raw `.bootstrap-version` text the
/// caller already read. The key is recomputed fresh on every call so a hit skips only the two
/// interpreter probes. A caller-owned `PRIME_AGENT_KERNEL_PYTHON` override never reaches this.
pub(super) fn has_prime_agent_runtime_memoized(
    python: &str,
    runtime_identity: &str,
    version_raw: &str,
    installed_identity: &str,
    venv: &Path,
) -> bool {
    let key = runtime_probe_key(python, runtime_identity, version_raw, installed_identity);
    let memo_path = super::super::disk_memo::disk_memo_path(venv);
    if lock_probe_memo()
        .as_ref()
        .is_some_and(|memo| memo.contains_key(&key))
    {
        return true;
    }
    if super::super::disk_memo::disk_memo_hit(&memo_path, &key) {
        let mut memo = lock_probe_memo();
        let entries = memo.get_or_insert_with(HashMap::new);
        if entries.len() >= 16 {
            entries.clear();
        }
        entries.insert(key, memo_path);
        return true;
    }
    if !has_prime_agent_runtime(python).unwrap_or(false) || !python_imports(python, "dill") {
        return false;
    }
    let mut memo = lock_probe_memo();
    let entries = memo.get_or_insert_with(HashMap::new);
    if entries.len() >= 16 {
        entries.clear();
    }
    super::super::disk_memo::disk_memo_write(&memo_path, &key);
    entries.insert(key, memo_path);
    true
}

/// Drop every memoized runtime-ready result, both layers: the in-process map dies with this call.
/// The next kernel start re-runs the probe.
pub fn invalidate_runtime_probe_cache() {
    let tracked: Vec<PathBuf> = lock_probe_memo()
        .take()
        .map(|memo| memo.values().cloned().collect())
        .unwrap_or_default();
    for path in tracked {
        super::super::disk_memo::disk_memo_invalidate(&path);
    }
}

/// Drop only the in-process memo layer, leaving the on-disk layer intact:
/// the fresh-process simulation the disk-memo oracles use. Unix only.
#[cfg(all(test, unix))]
pub(crate) fn clear_in_process_probe_memo_for_tests() {
    *lock_probe_memo() = None;
}
