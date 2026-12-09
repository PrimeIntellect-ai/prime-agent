use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

use anyhow::{anyhow, Context};
use sha2::Digest;

use super::{
    default_rlm_extra_uv_args, EnsureKernelPythonOptions, KernelPythonSkill,
    DEFAULT_RLM_EXTRA_PACKAGES,
};

mod layout;
mod probe;
mod runtime_source;
mod skills;
mod uv;
mod version;

use layout::home_dir;
pub(crate) use layout::{expand_home, home_kernel_venv_dir, resolve_writable_kernel_venv_dir};
pub use layout::{kernel_venv_dir, kernel_venv_python};
use layout::{remove_retired_venvs, retire_venv, retired_venvs};
pub use probe::invalidate_runtime_probe_cache;
#[cfg(all(test, unix))]
use probe::{clear_in_process_probe_memo_for_tests, installed_package_dir};
pub(crate) use probe::{
    has_prime_agent_runtime, missing_python_skill_import_labels, missing_rlm_extra_import_labels,
};
use probe::{has_prime_agent_runtime_memoized, installed_runtime_identity};
#[cfg(test)]
use probe::{installed_rlm_dir, lock_probe_memo, runtime_probe_key};
pub(crate) use runtime_source::bundled_machines_dir;
use runtime_source::collect_python_files;
pub(super) use runtime_source::{hash_runtime_source, require_runtime_source_dir};
pub(super) use runtime_source::{package_dir, packaged_runtime_dir};
#[cfg(test)]
use skills::{file_content_hash, read_python_skill_dependency_names};
use skills::{normalize_project_name, read_python_skill_project_name};
pub(crate) use skills::{normalize_python_skills, BootstrapPythonSkill};
pub(crate) use uv::ensure_uv;
#[cfg(test)]
use uv::windows_executable_candidates;
use version::{
    bootstrap_base_version_current, bootstrap_skill_key, bootstrap_version_current,
    read_bootstrap_version, read_bootstrap_version_raw, write_bootstrap_version,
    STATE_SNAPSHOT_REQUIREMENT,
};
#[cfg(test)]
use version::{recorded_skills_cover, BOOTSTRAP_SCHEMA};

const PYTHON_VERSION: &str = "3.11";
pub(crate) struct UvCommand<'a> {
    pub(super) executable: &'a str,
    pub(super) project: Option<&'a Path>,
}
pub(crate) const BOOTSTRAP_LOCK_NAME: &str = ".bootstrap.lock";
pub(crate) const BOOTSTRAP_LOCK_RETRY_MS: u64 = 100;
pub(crate) const BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS: u64 = 30_000;
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct BootstrapVersion {
    schema: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_uv_args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    python_skills: Option<Vec<BootstrapPythonSkill>>,
}

async fn run_async(command: &str, args: &[String], project: Option<&Path>) -> anyhow::Result<()> {
    let command = command.to_string();
    let args = args.to_vec();
    let project = project.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        let mut child = std::process::Command::new(&command);
        child.arg("--no-config").args(&args).stdin(Stdio::null());
        let mut env = crate::kernel::python_env::inherited_python_env();
        crate::kernel::python_env::sanitize_uv_path(&mut env, project.as_deref());
        child.env_clear().envs(env);
        crate::platform::process::set_no_window(&mut child);
        if cfg!(windows) {
            child.env("PYTHONUTF8", "1");
        }
        let status = child
            .status()
            .with_context(|| format!("failed to spawn {command}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(anyhow!(
                "{} {} failed with exit code {}",
                command,
                args.join(" "),
                status.code().unwrap_or(-1)
            ))
        }
    })
    .await
    .map_err(|e| anyhow!("bootstrap task join failed: {e}"))?
}

pub(crate) fn venv_candidate_path(venv: &Path) -> PathBuf {
    let name = venv.file_name().unwrap_or_default().to_string_lossy();
    venv.with_file_name(format!(
        "{name}.candidate-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
}

fn venv_structure_complete(venv: &Path) -> bool {
    kernel_venv_python(venv).exists() && venv.join("pyvenv.cfg").is_file()
}

pub(crate) fn recover_interrupted_venv_swap(venv: &Path) -> anyhow::Result<()> {
    if venv_structure_complete(venv) {
        return Ok(());
    }
    let Some((_, retired)) = retired_venvs(venv)
        .into_iter()
        .find(|(_, path)| venv_structure_complete(path))
    else {
        return Ok(());
    };
    let mut partial = None;
    if venv.exists() {
        let name = venv.file_name().unwrap_or_default().to_string_lossy();
        let aside = venv.with_file_name(format!(
            "{name}.partial-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::platform::rename_onto(venv, &aside)
            .with_context(|| format!("moving incomplete {} aside", venv.display()))?;
        partial = Some(aside);
    }
    crate::platform::rename_onto(&retired, venv)
        .with_context(|| format!("restoring {} from {}", venv.display(), retired.display()))?;
    // The staging sweep keeps entries named after a live pid, this process's
    // included, so the incomplete tree is removed here.
    if let Some(partial) = partial {
        let _ = std::fs::remove_dir_all(partial);
    }
    Ok(())
}

/// Move a fully built `candidate` onto the live `venv` path.
///
/// The old venv is renamed to `<venv>.stale-<unix-ms>` first. The live path
/// is absent only between the two renames; a killed process can leave it so,
/// and the next lock holder restores the retired copy. An incomplete candidate
/// is rejected before the live venv is touched, and a failed candidate move
/// restores the old venv at once. Once the new venv is in place, every retired
/// copy is removed.
pub(crate) fn swap_venv_into_place(candidate: &Path, venv: &Path) -> anyhow::Result<()> {
    if !venv_structure_complete(candidate) {
        anyhow::bail!("candidate venv {} is incomplete", candidate.display());
    }
    if !venv.exists() {
        crate::platform::rename_onto(candidate, venv)
            .with_context(|| format!("moving {} into {}", candidate.display(), venv.display()))?;
        remove_retired_venvs(venv);
        return Ok(());
    }
    let retired = retire_venv(venv)?;
    if let Err(error) = crate::platform::rename_onto(candidate, venv) {
        if let Err(restore) = crate::platform::rename_onto(&retired, venv) {
            return Err(anyhow::anyhow!(
                "moving {} into {} failed ({error:#}), and restoring {} from {} failed too \
                 ({restore:#})",
                candidate.display(),
                venv.display(),
                venv.display(),
                retired.display()
            ));
        }
        return Err(error)
            .with_context(|| format!("moving {} into {}", candidate.display(), venv.display()));
    }
    remove_retired_venvs(venv);
    Ok(())
}

pub(crate) async fn bootstrap_venv(
    venv: &Path,
    source_dir: &Path,
    runtime_identity: &str,
    python_skills: &[BootstrapPythonSkill],
    options: &EnsureKernelPythonOptions,
    project: Option<&Path>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(venv.parent().unwrap_or(Path::new("/")))?;
    let uv = ensure_uv(project)?;
    let uv_command = UvCommand {
        executable: &uv,
        project,
    };
    let python = kernel_venv_python(venv);

    let venv_str = venv.to_string_lossy().to_string();
    let python_str = python.to_string_lossy().to_string();
    let mut install_args = vec![
        "pip".to_string(),
        "install".to_string(),
        "--python".to_string(),
        python_str,
        source_dir.to_string_lossy().to_string(),
    ];
    install_args.push(STATE_SNAPSHOT_REQUIREMENT.to_string());
    for uv_arg in default_rlm_extra_uv_args() {
        install_args.push(uv_arg.to_string());
    }

    run_async(
        uv_command.executable,
        &[
            "python".to_string(),
            "install".to_string(),
            PYTHON_VERSION.to_string(),
        ],
        uv_command.project,
    )
    .await?;
    run_async(
        uv_command.executable,
        &[
            "venv".to_string(),
            venv_str,
            "--python".to_string(),
            PYTHON_VERSION.to_string(),
            "--managed-python".to_string(),
            "--seed".to_string(),
            "--relocatable".to_string(),
        ],
        uv_command.project,
    )
    .await?;
    run_async(uv_command.executable, &install_args, uv_command.project).await?;
    sync_python_skills(
        &uv_command,
        venv,
        &python,
        source_dir,
        runtime_identity,
        python_skills,
        options,
    )
    .await
}

fn displaces_install(existing: &BootstrapPythonSkill, skill: &BootstrapPythonSkill) -> bool {
    existing.package_path != skill.package_path
        && (existing.import_name == skill.import_name
            || normalize_project_name(&read_python_skill_project_name(existing))
                == normalize_project_name(&read_python_skill_project_name(skill)))
}

pub(crate) async fn sync_python_skills(
    uv: &UvCommand<'_>,
    venv: &Path,
    python: &Path,
    source_dir: &Path,
    runtime_identity: &str,
    python_skills: &[BootstrapPythonSkill],
    options: &EnsureKernelPythonOptions,
) -> anyhow::Result<()> {
    let version = read_bootstrap_version(venv);
    let current_python_skills: HashMap<String, BootstrapPythonSkill> = version
        .as_ref()
        .and_then(|v| v.python_skills.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|recorded| Path::new(&recorded.package_path).is_dir())
        .map(|s| (bootstrap_skill_key(&s), s))
        .collect();
    let python_str = python.to_string_lossy().to_string();
    let mut installed: HashMap<String, BootstrapPythonSkill> = current_python_skills;
    let mut missing: Vec<&BootstrapPythonSkill> = Vec::new();
    for skill in python_skills {
        let key = bootstrap_skill_key(skill);
        if installed.get(&key).is_some_and(|existing| {
            existing.pyproject_path == skill.pyproject_path
                && existing.pyproject_hash == skill.pyproject_hash
        }) {
            continue;
        }
        missing.push(skill);
    }
    if !missing.is_empty() {
        let mut shadowing: Vec<String> = Vec::new();
        let mut shadowed: Vec<(String, BootstrapPythonSkill)> = Vec::new();
        for skill in &missing {
            let skill_project = normalize_project_name(&read_python_skill_project_name(skill));
            installed.retain(|_, existing| {
                if !displaces_install(existing, skill) {
                    return true;
                }
                let existing_project = read_python_skill_project_name(existing);
                if normalize_project_name(&existing_project) != skill_project {
                    shadowed.push((bootstrap_skill_key(skill), existing.clone()));
                    if !shadowing.contains(&existing_project) {
                        shadowing.push(existing_project);
                    }
                }
                false
            });
        }
        let mut uninstall_failed = false;
        if !shadowing.is_empty() {
            let mut uninstall_args = vec![
                "pip".to_string(),
                "uninstall".to_string(),
                "--python".to_string(),
                python_str.clone(),
            ];
            uninstall_args.extend(shadowing.iter().cloned());
            if let Err(error) = run_async(uv.executable, &uninstall_args, uv.project).await {
                options.report(&format!(
                    "Warning: failed to uninstall the Python skill distributions this sync replaces ({shadowing:?}); the next session retries: {error}"
                ));
                uninstall_failed = true;
            }
        }
        let mut install_args = vec![
            "pip".to_string(),
            "install".to_string(),
            "--python".to_string(),
            python_str.clone(),
            source_dir.to_string_lossy().to_string(),
        ];
        for skill in &missing {
            install_args.push("--editable".to_string());
            install_args.push(skill.package_path.clone());
        }
        if run_async(uv.executable, &install_args, uv.project)
            .await
            .is_ok()
        {
            for skill in &missing {
                installed.insert(bootstrap_skill_key(skill), (*skill).clone());
            }
        } else {
            for skill in &missing {
                let result = run_async(
                    uv.executable,
                    &[
                        "pip".to_string(),
                        "install".to_string(),
                        "--python".to_string(),
                        python_str.clone(),
                        source_dir.to_string_lossy().to_string(),
                        "--editable".to_string(),
                        skill.package_path.clone(),
                    ],
                    uv.project,
                )
                .await;
                match result {
                    Ok(()) => {
                        installed.insert(bootstrap_skill_key(skill), (*skill).clone());
                    }
                    Err(error) => options.report(&format!(
                        "Warning: Python skill {} failed to install and will be unavailable: {error}",
                        skill.import_name
                    )),
                }
            }
        }
        if uninstall_failed {
            for (skill_key, existing) in shadowed {
                installed.remove(&skill_key);
                installed.insert(bootstrap_skill_key(&existing), existing);
            }
        }
    }
    let mut merged: Vec<BootstrapPythonSkill> = installed.into_values().collect();
    merged.sort_by(|a, b| {
        a.package_path
            .cmp(&b.package_path)
            .then(a.import_name.cmp(&b.import_name))
    });
    write_bootstrap_version(venv, runtime_identity, &merged)
}

pub(crate) fn kernel_base_ready(python: &str, venv: &Path, runtime_identity: &str) -> bool {
    let (version, raw) = read_bootstrap_version_raw(venv);
    bootstrap_base_version_current(version, runtime_identity)
        && has_prime_agent_runtime_memoized(
            python,
            runtime_identity,
            &raw,
            &installed_runtime_identity(Path::new(python), venv),
            venv,
        )
}

pub(crate) fn kernel_ready(
    python: &str,
    venv: &Path,
    runtime_identity: &str,
    python_skills: &[BootstrapPythonSkill],
) -> bool {
    let (version, raw) = read_bootstrap_version_raw(venv);
    bootstrap_version_current(version.as_ref(), runtime_identity, python_skills)
        && has_prime_agent_runtime_memoized(
            python,
            runtime_identity,
            &raw,
            &installed_runtime_identity(Path::new(python), venv),
            venv,
        )
}

#[cfg(test)]
mod tests;
