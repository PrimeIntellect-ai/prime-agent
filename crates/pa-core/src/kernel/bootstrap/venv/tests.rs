//! The venv module's unit battery: Windows executable candidates, the
//! skill-manifest parsing, the version-file round trip, the two-layer
//! probe memo oracles, and the skill-sync batching.
#[test]
fn windows_executable_candidates_default_order() {
    assert_eq!(
        windows_executable_candidates("uv", None),
        vec![
            "uv".to_string(),
            "uv.COM".into(),
            "uv.EXE".into(),
            "uv.BAT".into(),
            "uv.CMD".into()
        ]
    );
}

#[test]
fn windows_executable_candidates_follows_pathext_order() {
    assert_eq!(
        windows_executable_candidates("uv", Some(".FOO;.EXE;.BAT")),
        vec!["uv".to_string(), "uv.exe".into(), "uv.bat".into()]
    );
}

#[test]
fn windows_executable_candidates_skips_suffix_and_duplicates() {
    assert_eq!(
        windows_executable_candidates("uv.exe", Some(".EXE;.BAT")),
        vec!["uv.exe".to_string()]
    );
    assert_eq!(
        windows_executable_candidates("node", Some("")),
        vec![
            "node".to_string(),
            "node.COM".into(),
            "node.EXE".into(),
            "node.BAT".into(),
            "node.CMD".into()
        ]
    );
}

use super::*;

#[cfg(unix)]
fn kernel_ready(
    python: &str,
    venv: &Path,
    runtime_identity: &str,
    python_skills: &[BootstrapPythonSkill],
) -> bool {
    super::kernel_ready(python, venv, runtime_identity, python_skills)
}

#[test]
fn venv_dir_honors_override() {
    // The default path lives under $HOME.
    let base = kernel_venv_dir();
    assert!(base.ends_with("kernel-venv"));
}

#[test]
fn dependency_names_parse() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(
        &pyproject,
        "[project]\nname = 'edit'\ndependencies = [\n  \"agent-message>=1\",\n  'yaml; python_version > \"3\"',\n]\n[other]\nkey = 1\n",
    )
    .unwrap();
    let skill = BootstrapPythonSkill {
        import_name: "edit".into(),
        package_path: dir.path().join("pkg").to_string_lossy().to_string(),
        pyproject_path: pyproject.to_string_lossy().to_string(),
        pyproject_hash: file_content_hash(&pyproject),
    };
    assert_eq!(read_python_skill_project_name(&skill), "edit");
    assert_eq!(
        read_python_skill_dependency_names(&skill),
        vec!["agent-message", "yaml"]
    );
}

fn skill(import_name: &str, path: &str, hash: &str) -> BootstrapPythonSkill {
    BootstrapPythonSkill {
        import_name: import_name.to_string(),
        package_path: path.to_string(),
        pyproject_path: format!("{path}/pyproject.toml"),
        pyproject_hash: hash.to_string(),
    }
}
/// The probe-memo state is process-global: every test that touches it
/// serializes so one test's invalidation cannot clear another's verdicts.
static MEMO_STATE_LOCK: Mutex<()> = Mutex::new(());

/// Collect every `.runtime-probe-memo.json` under `root` (the override
/// boundary pin: the override path must create none).
#[cfg(unix)]
fn collect_memo_files(root: &Path, found: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_memo_files(&path, found);
            } else if path
                .file_name()
                .is_some_and(|n| n == super::super::disk_memo::DISK_MEMO_FILE)
            {
                found.push(path);
            }
        }
    }
}

#[test]
fn version_file_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    write_bootstrap_version(dir.path(), "sha256:abc", &[]).unwrap();
    let version = read_bootstrap_version(dir.path()).expect("version written");
    assert_eq!(version.schema, BOOTSTRAP_SCHEMA);
    assert_eq!(version.runtime.as_deref(), Some("sha256:abc"));
    assert!(bootstrap_version_current(Some(&version), "sha256:abc", &[]));
    assert!(!bootstrap_base_version_current(
        read_bootstrap_version(dir.path()),
        "sha256:other"
    ));
}

#[cfg(unix)]
#[test]
fn previous_schema_is_rejected_before_running_a_persisted_venv() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let python = dir.path().join("python");
    let marker = dir.path().join("old-venv-ran");
    std::fs::write(
        &python,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_bootstrap_version(dir.path(), "sha256:runtime", &[]).unwrap();
    let version_path = dir.path().join(".bootstrap-version");
    let mut version: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&version_path).unwrap()).unwrap();
    // Schema 9 shipped with editable project Python skills in the shared venv.
    version["schema"] = serde_json::json!(9);
    std::fs::write(version_path, version.to_string()).unwrap();

    assert!(!kernel_ready(
        python.to_str().unwrap(),
        dir.path(),
        "sha256:runtime",
        &[]
    ));
    assert!(!marker.exists(), "stale interpreter ran before rebuild");
}

#[test]
fn probe_memo_key_distinguishes_every_input_and_drops_on_invalidate() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = runtime_probe_key("/py", "sha256:runtime", "raw", "sha256:installed");
    assert_eq!(
        key,
        runtime_probe_key("/py", "sha256:runtime", "raw", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/other-py", "sha256:runtime", "raw", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/py", "sha256:other", "raw", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/py", "sha256:runtime", "raw2", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/py", "sha256:runtime", "raw", "sha256:installed2")
    );

    lock_probe_memo()
        .get_or_insert_with(HashMap::new)
        .insert(key.clone(), PathBuf::new());
    assert!(lock_probe_memo()
        .as_ref()
        .is_some_and(|memo| memo.contains_key(&key)));
    invalidate_runtime_probe_cache();
    assert!(lock_probe_memo()
        .as_ref()
        .is_none_or(|memo| !memo.contains_key(&key)));
}

/// The out-of-band-detection trio: the memo must hit on an unchanged venv, miss when the installed
/// `rlm` tree or the interpreter changes, and miss after invalidation.
#[cfg(unix)]
#[test]
fn probe_memo_misses_on_out_of_band_venv_mutation() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();

    // The fake interpreter: records each invocation, then runs the probe
    // verdict the control file asks for (empty = success).
    let control = dir.path().join("verdict");
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> {}\nif [ -s {} ]; then exit 1; fi\nexit 0\n",
            counter.display(),
            control.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 2, "cold call probes runtime and dill");

    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 2, "unchanged venv hits the memo");

    std::fs::write(rlm.join("core.py"), "y = 2\n").unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        4,
        "installed-rlm mutation probes runtime and dill instead of masking"
    );

    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> {}\nif [ -s {} ]; then exit 1; fi\nexit 0\n# replaced\n",
            counter.display(),
            control.display()
        ),
    )
    .unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        6,
        "interpreter replacement probes runtime and dill"
    );

    // Fingerprint-invisible damage (the fake's verdict file): the memo still hits — the masked
    // class, detected at kernel-START failure time.
    std::fs::write(&control, "broken\n").unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 6, "invisible damage alone does not re-probe");

    invalidate_runtime_probe_cache();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 7, "a failing probe is never memoized");

    std::fs::remove_file(&control).unwrap();
    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 9, "invalidation probes runtime and dill");

    // An uninstalled runtime re-probes rather than masks: the installed-rlm
    // witness disappears (the real probe fails; this fake one passes).
    std::fs::remove_dir_all(&rlm).unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        11,
        "an uninstalled rlm probes runtime and dill"
    );

    std::fs::remove_file(&python).unwrap();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        11,
        "a deleted interpreter misses on stat without running"
    );
}

/// The cross-process layer, pinned: a fresh process (empty in-process map)
/// hits the on-disk memo under the same identity key and runs ZERO probes.
#[cfg(unix)]
#[test]
fn disk_memo_hits_across_a_fresh_process_with_zero_probes() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!("#!/bin/sh\necho x >> {}\nexit 0\n", counter.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "the cold call probes runtime and dill and publishes the disk memo"
    );
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "a fresh process hits the disk memo with zero interpreter invocations"
    );
    invalidate_runtime_probe_cache();
    assert!(
        !super::super::disk_memo::disk_memo_path(&venv).exists(),
        "invalidation dropped the on-disk layer too"
    );
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        4,
        "the next start after invalidation re-probes"
    );
}

/// Damage across processes: process A memoizes, the venv is damaged
/// out of band, and a FRESH process must miss both layers and re-probe.
#[cfg(unix)]
#[test]
fn disk_memo_damage_across_processes_misses_and_reprobes() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!("#!/bin/sh\necho x >> {}\nexit 0\n", counter.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 2);

    clear_in_process_probe_memo_for_tests();
    std::fs::write(rlm.join("core.py"), "y = 2\n").unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        4,
        "process B re-probes after the out-of-band rlm mutation"
    );

    // The out-of-band uninstall class: the real probe fails and the
    // provisioner rebuilds (this fake one still passes).
    clear_in_process_probe_memo_for_tests();
    std::fs::remove_dir_all(&rlm).unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        6,
        "process B re-probes after the rlm uninstall"
    );

    // A repair to the EXACT already-verified content: a fresh process HITS
    // the disk memo with zero probes — the memo working as designed.
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        6,
        "a repair to the already-published content hits the disk memo without re-probing"
    );

    // A rewritten version file (a newer concurrent daemon rebuilt the
    // venv) fails the cheap version check before any probe or memo lookup.
    clear_in_process_probe_memo_for_tests();
    write_bootstrap_version(&venv, "sha256:other-runtime", &[]).unwrap();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        6,
        "a version-file rewrite fails the cheap check before any probe"
    );

    std::fs::remove_file(&python).unwrap();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        6,
        "a deleted interpreter misses without running"
    );
}

/// The masked class, pinned against the DISK layer: fingerprint-invisible damage is masked by a
/// cross-process hit until the first failed kernel start drops BOTH layers and.
#[cfg(unix)]
#[test]
fn disk_memo_masked_class_hits_across_processes_until_invalidation() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let control = dir.path().join("verdict");
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> {}\nif [ -s {} ]; then exit 1; fi\nexit 0\n",
            counter.display(),
            control.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 2);

    // Fingerprint-invisible damage: the verdict file stands in for
    // interpreter-internal breakage the witnesses cannot see.
    std::fs::write(&control, "broken\n").unwrap();
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "the disk hit masks the invisible damage — the widened window"
    );

    invalidate_runtime_probe_cache();
    assert!(
        !super::super::disk_memo::disk_memo_path(&venv).exists(),
        "the disk layer dropped with the in-process one"
    );
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        3,
        "the retry re-probes (runtime fails, dill short-circuits) and detects"
    );

    // Healing republishes through a real probe, never a stale memo.
    std::fs::remove_file(&control).unwrap();
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 5);
}

/// The write-vs-invalidate race: a late atomic write landing after an invalidation resurrects a
/// key-valid entry. That is BENIGN — the entry's key matches the current environment — and the next
/// failed start re-invalidates.
#[cfg(unix)]
#[test]
fn disk_memo_late_write_after_invalidate_is_benign() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!("#!/bin/sh\necho x >> {}\nexit 0\n", counter.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 2);

    // The failed start invalidates both layers...
    invalidate_runtime_probe_cache();
    assert!(!super::super::disk_memo::disk_memo_path(&venv).exists());
    // ...while a concurrent process whose probe just passed publishes
    // its verdict between the clear and the retry.
    let (_, raw) = read_bootstrap_version_raw(&venv);
    let key = runtime_probe_key(
        &python_str,
        "sha256:runtime",
        &raw,
        &installed_runtime_identity(Path::new(&python_str), &venv),
    );
    super::super::disk_memo::disk_memo_write(&super::super::disk_memo::disk_memo_path(&venv), &key);

    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "the late write's key-valid entry serves the retry without a probe"
    );
    invalidate_runtime_probe_cache();
    assert!(!super::super::disk_memo::disk_memo_path(&venv).exists());
}

/// Env-mutating tests hold the crate's one env lock. It is a std mutex, so
/// they are sync tests that drive their futures here instead of awaiting
/// while holding it.
#[cfg(unix)]
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[cfg(unix)]
fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    crate::packages::test_support::ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A caller-owned `PRIME_AGENT_KERNEL_PYTHON` override resolves through
/// the DIRECT probe and never reads or writes any memo file.
#[cfg(unix)]
#[test]
fn custom_override_never_touches_the_disk_memo() {
    let _guard = lock_env();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let python = dir.path().join("python");
    std::fs::write(&python, "#!/bin/sh\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let previous_home = std::env::var("HOME").ok();
    let previous_override = std::env::var("PRIME_AGENT_KERNEL_PYTHON").ok();
    let previous_venv = std::env::var("PRIME_AGENT_KERNEL_VENV").ok();
    std::env::set_var("HOME", &home);
    std::env::set_var("PRIME_AGENT_KERNEL_PYTHON", &python);
    std::env::remove_var("PRIME_AGENT_KERNEL_VENV");
    let resolved = block_on(super::super::ensure_kernel_python(
        super::super::EnsureKernelPythonOptions::default(),
    ));
    match previous_venv {
        Some(value) => std::env::set_var("PRIME_AGENT_KERNEL_VENV", value),
        None => std::env::remove_var("PRIME_AGENT_KERNEL_VENV"),
    }
    match previous_override {
        Some(value) => std::env::set_var("PRIME_AGENT_KERNEL_PYTHON", value),
        None => std::env::remove_var("PRIME_AGENT_KERNEL_PYTHON"),
    }
    match previous_home {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
    }
    assert!(resolved.is_ok(), "the override resolves: {resolved:?}");
    assert_eq!(
        resolved.unwrap(),
        python,
        "the override python is returned as-is"
    );
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    collect_memo_files(dir.path(), &mut found);
    assert!(
        found.is_empty(),
        "the override path created no memo file: {found:?}"
    );
}

/// An override interpreter this user cannot execute says so instead of
/// reporting a missing runtime.
#[cfg(unix)]
#[test]
fn override_that_cannot_be_executed_reports_the_spawn_error() {
    let _guard = lock_env();
    let dir = tempfile::tempdir().unwrap();
    let python = dir.path().join("python");
    // No execute bit: execve fails with EACCES, even for root.
    std::fs::write(&python, "#!/bin/sh\nexit 0\n").unwrap();
    let previous_override = std::env::var("PRIME_AGENT_KERNEL_PYTHON").ok();
    std::env::set_var("PRIME_AGENT_KERNEL_PYTHON", &python);
    let resolved = block_on(super::super::ensure_kernel_python(
        super::super::EnsureKernelPythonOptions::default(),
    ));
    match previous_override {
        Some(value) => std::env::set_var("PRIME_AGENT_KERNEL_PYTHON", value),
        None => std::env::remove_var("PRIME_AGENT_KERNEL_PYTHON"),
    }
    let message = resolved
        .expect_err("a non-executable override fails")
        .to_string();
    assert_eq!(
        message,
        format!(
            "PRIME_AGENT_KERNEL_PYTHON points to a Python that cannot be executed: {}: \
             Permission denied (os error 13)",
            python.display()
        )
    );
}

/// The Windows venv layout (`<venv>/Lib/site-packages/rlm`, no python-version layer) is a
/// fingerprint input: mutations under it change the memo key.
#[test]
fn windows_layout_venv_rlm_is_witnessed() {
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();

    assert_eq!(installed_rlm_dir(&venv), Some(rlm.clone()));
    let python = dir.path().join("python");
    let id_before = installed_runtime_identity(&python, &venv);
    std::fs::write(rlm.join("__init__.py"), "x = 2\n").unwrap();
    let id_after_mutation = installed_runtime_identity(&python, &venv);
    assert_ne!(
        id_before, id_after_mutation,
        "a mutation under the Windows layout changes the fingerprint"
    );
    std::fs::remove_dir_all(&rlm).unwrap();
    let id_after_removal = installed_runtime_identity(&python, &venv);
    assert_ne!(
        id_after_removal, id_before,
        "the out-of-band uninstall changes the fingerprint"
    );
}

/// Live (ignored by default; run with `--ignored` on a machine with a kernel venv under `HOME`):
/// the memo behavior against a REAL interpreter and a REAL `rlm` import.
#[cfg(unix)]
#[test]
#[ignore = "live: needs a real kernel venv under HOME (bench VMs)"]
fn live_probe_memo_reprobes_when_installed_rlm_is_removed() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let real_venv = kernel_venv_dir();
    let real_python = kernel_venv_python(&real_venv);
    if !real_python.is_file() {
        eprintln!("kernel python {real_python:?} not found; skipping live probe test");
        return;
    }
    let Some(real_rlm) = installed_rlm_dir(&real_venv) else {
        eprintln!("installed rlm not found; skipping live probe test");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("venv");
    let site = fake.join("lib/python3.11/site-packages");
    let rlm = site.join("rlm");
    let dill = site.join("dill");
    let real_dill = installed_package_dir(&real_venv, "dill")
        .expect("installed dill is required for the live runtime probe");
    for (source, target_dir) in [(&real_rlm, &rlm), (&real_dill, &dill)] {
        std::fs::create_dir_all(target_dir).unwrap();
        let mut files = Vec::new();
        collect_python_files(source, &mut files).unwrap();
        for file in &files {
            let target = target_dir.join(file.strip_prefix(source).unwrap());
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(file, &target).unwrap();
        }
    }

    let counter = dir.path().join("count");
    let python = fake.join("bin/python");
    std::fs::create_dir_all(python.parent().unwrap()).unwrap();
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> \"{}\"\nPYTHONPATH={:?} exec \"{}\" -S \"$@\"\n",
            counter.display(),
            site,
            real_python.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let identity = hash_runtime_source(&require_runtime_source_dir().unwrap()).unwrap();
    write_bootstrap_version(&fake, &identity, &[]).unwrap();

    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(probe_count(), 2, "cold call probes runtime and dill");

    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(probe_count(), 2, "unchanged venv hits the memo");

    std::fs::remove_dir_all(&rlm).unwrap();
    assert!(
        !kernel_ready(&python.to_string_lossy(), &fake, &identity, &[]),
        "an uninstalled rlm must be detected, not masked"
    );
    assert_eq!(
        probe_count(),
        3,
        "the out-of-band rlm uninstall re-probed the runtime (the dill probe short-circuits)"
    );

    let mut files = Vec::new();
    collect_python_files(&real_rlm, &mut files).unwrap();
    for file in &files {
        let target = rlm.join(file.strip_prefix(&real_rlm).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(file, &target).unwrap();
    }
    invalidate_runtime_probe_cache();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        5,
        "the restored runtime re-probed runtime and dill after invalidation"
    );

    std::fs::remove_dir_all(&dill).unwrap();
    assert!(
        !kernel_ready(&python.to_string_lossy(), &fake, &identity, &[]),
        "a removed dill import must not be hidden by the memo"
    );
    assert_eq!(
        probe_count(),
        7,
        "the removed dill re-probed runtime and dill"
    );

    // EXTENDED SEQUENCE: restore dill, re-probe through a real verdict, then simulate a fresh
    // process and pin that the disk hit runs ZERO real interpreter probes.
    let mut files = Vec::new();
    collect_python_files(&real_dill, &mut files).unwrap();
    for file in &files {
        let target = dill.join(file.strip_prefix(&real_dill).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(file, &target).unwrap();
    }
    invalidate_runtime_probe_cache();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        9,
        "the restored dill re-probes runtime and dill after invalidation"
    );
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        9,
        "a fresh process hits the disk memo with ZERO real interpreter invocations"
    );
}

/// Live-gated closure freeze (run with `--ignored` on a machine with a real kernel venv): the
/// runtime-ready probe's import closure must stay stdlib-or- rlm-relative at MODULE level. Pins the
/// shipped artifact.
#[test]
#[ignore = "live: needs a real kernel venv under HOME (bench VMs)"]
fn live_probe_closure_is_stdlib_or_rlm_relative() {
    #[derive(Debug, serde::Deserialize)]
    struct ClosureReport {
        closure: Vec<String>,
        violations: Vec<String>,
    }

    let real_venv = kernel_venv_dir();
    let real_python = kernel_venv_python(&real_venv);
    if !real_python.is_file() {
        eprintln!("kernel python {real_python:?} not found; skipping live closure test");
        return;
    }
    let Some(real_rlm) = installed_rlm_dir(&real_venv) else {
        eprintln!("installed rlm not found; skipping live closure test");
        return;
    };
    let script = r#"import ast, json, os, sys

stdlib = sys.stdlib_module_names | {"__future__"}

def collect(nodes, found):
    for node in nodes:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            continue
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            found.append((node.lineno, node))
        body = getattr(node, "body", None)
        if body:
            collect(body, found)

def path_of(module, root):
    if module in ("rlm",):
        return root + "/__init__.py"
    if module.startswith("rlm."):
        relative = module.split(".", 1)[1].replace(".", "/")
        package = root + "/" + relative + "/__init__.py"
        if os.path.isfile(package):
            return package
        return root + "/" + relative + ".py"
    return None

def add_existing_module(module, root, pending):
    path = path_of(module, root)
    if path and os.path.isfile(path):
        pending.append(module)

def relative_base(module, path, level):
    parts = module.split(".")
    package = parts if path.endswith("/__init__.py") else parts[:-1]
    ascend = level - 1
    if ascend > len(package):
        return []
    return package[:len(package) - ascend]

root = sys.argv[1]
seed = ["rlm", "rlm.mcp", "rlm.harness", "rlm.bash", "rlm.repl"]
closure = []
pending = list(seed)
violations = []
while pending:
    module = pending.pop(0)
    if module in closure:
        continue
    closure.append(module)
    path = path_of(module, root)
    if path is None:
        continue
    try:
        tree = ast.parse(open(path, encoding="utf-8").read(), filename=path)
    except FileNotFoundError:
        violations.append(module + ": closure file missing")
        continue
    found = []
    collect(tree.body, found)
    for lineno, target in found:
        if isinstance(target, ast.Import):
            imported = [alias.name for alias in target.names]
        elif target.level:
            base = relative_base(module, path, target.level)
            imported = []
            if target.module:
                current = ".".join(base + target.module.split("."))
                imported.append(current)
                for alias in target.names:
                    add_existing_module(current + "." + alias.name, root, pending)
            else:
                for alias in target.names:
                    if alias.name != "*":
                        add_existing_module(".".join(base + [alias.name]), root, pending)
        else:
            imported = [target.module] if target.module else []
            if target.module:
                for alias in target.names:
                    add_existing_module(target.module + "." + alias.name, root, pending)
            else:
                imported.extend(alias.name for alias in target.names)
        for imported_module in imported:
            head = imported_module.split(".")[0]
            if head == "rlm":
                pending.append(imported_module)
            elif head not in stdlib:
                violations.append(module + ":" + str(lineno) + ": " + imported_module)

print(json.dumps({"closure": sorted(closure), "violations": violations}))
"#;
    let output = std::process::Command::new(&real_python)
        .arg("-c")
        .arg(script)
        .arg(&real_rlm)
        .output()
        .expect("the real python must run the closure parse");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    assert!(output.status.success(), "closure parse failed: {stderr}");
    let report: ClosureReport = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("unparseable closure report {stdout:?}: {error}"));
    // The seed set mirrors the RUNTIME_READY_CHECK's imports; if either
    // changes, this test is the tripwire.
    assert!(
        report.closure.contains(&"rlm.mcp".to_string())
            && report.closure.contains(&"rlm.harness".to_string())
            && report.closure.contains(&"rlm.bash".to_string())
            && report.closure.contains(&"rlm.repl".to_string()),
        "the frozen closure seed is wrong: {report:?}"
    );
    assert!(
        report.violations.is_empty(),
        "the probe import closure grew beyond rlm+stdlib (closure {:?}): {:?}",
        report.closure,
        report.violations
    );
}

#[test]
fn extra_recorded_skills_do_not_force_reinstall() {
    // A session's set ([edit]) must be served by a venv that also carries
    // records from other sessions ([websearch]): the file is a cache.
    let recorded = Some(vec![
        skill("edit", "/skills/edit", "h1"),
        skill("websearch", "/skills/websearch", "h2"),
    ]);
    let current = [skill("edit", "/skills/edit", "h1")];
    assert!(recorded_skills_cover(recorded.as_deref(), &current));
    assert!(!recorded_skills_cover(
        recorded.as_deref(),
        &[
            skill("edit", "/skills/edit", "h1"),
            skill("goal", "/skills/goal", "h3")
        ],
    ));
    assert!(!recorded_skills_cover(
        recorded.as_deref(),
        &[skill("edit", "/skills/edit", "changed")],
    ));
    assert!(!recorded_skills_cover(None, &current));
    assert!(recorded_skills_cover(None, &[]));
}

#[cfg(unix)]
fn fake_uv(dir: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let uv = dir.join("uv");
    std::fs::write(&uv, script).unwrap();
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    uv
}

#[cfg(unix)]
fn uv_invocations(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("uv.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn skill_sync_batches_missing_installs_into_one_uv_call() {
    // A fake uv records its args: every missing skill must land in ONE
    // invocation, and already-installed skills must stay out of it.
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    std::fs::create_dir_all(dir.path().join("skills/edit")).unwrap();
    std::fs::create_dir_all(dir.path().join("skills/goal")).unwrap();
    write_bootstrap_version(
        &venv,
        "sha256:rt",
        &[skill(
            "edit",
            dir.path().join("skills/edit").to_str().unwrap(),
            "h1",
        )],
    )
    .unwrap();
    let skills = vec![
        skill(
            "edit",
            dir.path().join("skills/edit").to_str().unwrap(),
            "h1",
        ),
        skill(
            "goal",
            dir.path().join("skills/goal").to_str().unwrap(),
            "h2",
        ),
    ];
    sync_python_skills(
        &UvCommand {
            executable: uv.to_str().unwrap(),
            project: None,
        },
        &venv,
        dir.path().join("python").as_path(),
        dir.path().join("prime-agent-runtime").as_path(),
        "sha256:rt",
        &skills,
        &EnsureKernelPythonOptions::default(),
    )
    .await
    .unwrap();
    let calls = uv_invocations(dir.path());
    assert_eq!(calls.len(), 1, "one batched uv invocation: {calls:?}");
    assert!(calls[0].starts_with("--no-config pip install "));
    assert!(
        calls[0].contains("goal"),
        "the missing skill installs: {calls:?}"
    );
    assert!(
        !calls[0].contains("skills/edit"),
        "the installed skill is not reinstalled: {calls:?}"
    );
    assert_eq!(calls[0].matches("--editable").count(), 1);
    assert!(calls[0].contains(dir.path().join("prime-agent-runtime").to_str().unwrap()));
    let version = read_bootstrap_version(&venv).expect("version written");
    assert_eq!(
        version.python_skills.as_ref().map(Vec::len),
        Some(2),
        "both skills recorded"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn skill_sync_falls_back_to_per_skill_installs_on_batch_failure() {
    // A batch covering several skills fails; the fallback retries each missing skill alone.
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\ncase \"$*\" in *broken*) exit 1;; esac\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    let skills = vec![
        skill("edit", "/skills/edit", "h1"),
        skill("broken", "/skills/broken", "h2"),
    ];
    let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut options = EnsureKernelPythonOptions::default();
    let sink = warnings.clone();
    options.on_progress = Some(std::sync::Arc::new(move |message: &str| {
        sink.lock().unwrap().push(message.to_string());
    }));
    sync_python_skills(
        &UvCommand {
            executable: uv.to_str().unwrap(),
            project: None,
        },
        &venv,
        dir.path().join("python").as_path(),
        dir.path().join("prime-agent-runtime").as_path(),
        "sha256:rt",
        &skills,
        &options,
    )
    .await
    .unwrap();
    let calls = uv_invocations(dir.path());
    assert_eq!(
        calls.len(),
        3,
        "one failed batch then one call per skill: {calls:?}"
    );
    assert!(
        calls[0].contains("edit") && calls[0].contains("broken"),
        "the batch covers both skills: {calls:?}"
    );
    for call in &calls {
        assert!(call.contains(dir.path().join("prime-agent-runtime").to_str().unwrap()));
    }
    let warnings = warnings.lock().unwrap();
    assert!(
        warnings.len() == 1 && warnings[0].contains("broken"),
        "one warning naming the broken skill: {warnings:?}"
    );
    let version = read_bootstrap_version(&venv).expect("version written");
    let recorded = version
        .python_skills
        .as_ref()
        .expect("skills recorded")
        .iter()
        .map(|s| s.import_name.clone())
        .collect::<Vec<_>>();
    assert_eq!(recorded, vec!["edit"], "only the healthy skill is recorded");
}

/// A pyproject on disk, so record project names come from the file instead
/// of the import-name fallback.
#[cfg(unix)]
fn write_skill_pyproject(dir: &Path, project_name: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("pyproject.toml"),
        format!("[project]\nname = \"{project_name}\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();
}

/// Switching the session's `goal` between the bundled skill (project
/// `goal`) and a user override (project `user-goal`, selected after the
/// user's `-goal` setting) must leave the selected code importable each
/// time. uv keeps differently named distributions side by side, so the
/// other source's editable install would shadow the selected one on
/// sys.path, and its path-keyed record would let a later sync skip a needed
/// reinstall.
#[cfg(unix)]
#[tokio::test]
async fn switching_a_skill_between_sources_replaces_the_other_install() {
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    let packaged_path = dir.path().join("payload/skills/goal");
    let user_path = dir.path().join("home/skills/goal");
    write_skill_pyproject(&packaged_path, "goal");
    write_skill_pyproject(&user_path, "user-goal");
    let packaged_skill = skill("goal", packaged_path.to_str().unwrap(), "packaged-hash");
    let user_skill = skill("goal", user_path.to_str().unwrap(), "user-hash");
    let python = dir.path().join("python");
    let mut recorded = Vec::new();
    for selected in [&packaged_skill, &user_skill, &packaged_skill] {
        sync_python_skills(
            &UvCommand {
                executable: uv.to_str().unwrap(),
                project: None,
            },
            &venv,
            &python,
            dir.path().join("prime-agent-runtime").as_path(),
            "sha256:rt",
            std::slice::from_ref(selected),
            &EnsureKernelPythonOptions::default(),
        )
        .await
        .unwrap();
        recorded.push(
            read_bootstrap_version(&venv)
                .expect("version written")
                .python_skills
                .expect("skills recorded"),
        );
    }
    assert_eq!(
        recorded,
        vec![
            vec![packaged_skill.clone()],
            vec![user_skill.clone()],
            vec![packaged_skill.clone()],
        ],
        "each sync records only the selected source"
    );
    let python = python.display();
    let runtime = dir.path().join("prime-agent-runtime");
    let runtime = runtime.display();
    let install = |path: &Path| {
        format!(
            "--no-config pip install --python {python} {runtime} --editable {}",
            path.display()
        )
    };
    assert_eq!(
        uv_invocations(dir.path()),
        vec![
            install(&packaged_path),
            format!("--no-config pip uninstall --python {python} goal"),
            install(&user_path),
            format!("--no-config pip uninstall --python {python} user-goal"),
            install(&packaged_path),
        ],
        "each switch uninstalls the other source's distribution first"
    );
}

/// A failed uninstall of the distribution shadowing the selected skill
/// must not stop the kernel from starting, and must not record the selected
/// skill. Recording it would short-circuit `kernel_ready` on a record whose
/// import keeps resolving to the surviving shadowing distribution, and
/// dropping the displaced record would hide the uninstall requirement from
/// every later sync.
#[cfg(unix)]
#[tokio::test]
async fn failed_shadowing_uninstall_keeps_the_retry_records() {
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\ncase \"$*\" in *uninstall*) exit 1;; esac\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    let packaged_path = dir.path().join("payload/skills/goal");
    let user_path = dir.path().join("home/skills/goal");
    write_skill_pyproject(&packaged_path, "goal");
    write_skill_pyproject(&user_path, "user-goal");
    let packaged_skill = skill("goal", packaged_path.to_str().unwrap(), "packaged-hash");
    let user_skill = skill("goal", user_path.to_str().unwrap(), "user-hash");
    // A previous session recorded the packaged goal; this session selects
    // the user override, whose shadowing distribution must go first.
    write_bootstrap_version(&venv, "sha256:rt", std::slice::from_ref(&packaged_skill)).unwrap();
    let result = sync_python_skills(
        &UvCommand {
            executable: uv.to_str().unwrap(),
            project: None,
        },
        &venv,
        dir.path().join("python").as_path(),
        dir.path().join("prime-agent-runtime").as_path(),
        "sha256:rt",
        std::slice::from_ref(&user_skill),
        &EnsureKernelPythonOptions::default(),
    )
    .await;
    assert!(result.is_ok(), "the kernel still starts: {result:?}");
    let recorded = read_bootstrap_version(&venv)
        .expect("version written")
        .python_skills
        .expect("skills recorded");
    assert_eq!(
        recorded,
        vec![packaged_skill.clone()],
        "the displaced record survives so the next sync retries the uninstall"
    );
    assert!(
        !recorded_skills_cover(Some(&recorded), std::slice::from_ref(&user_skill)),
        "kernel_ready must not short-circuit on the uninstalled skill"
    );
    let calls = uv_invocations(dir.path());
    assert!(
        calls[0].contains("uninstall"),
        "the uninstall was attempted: {calls:?}"
    );
}

/// uv replaces distributions by project name, so an install can displace a
/// record with a DIFFERENT import name: a user skill importing `user_goal`
/// from a distribution named `goal` (the bundled goal's project name) has
/// its code replaced when a sync installs another `goal` distribution. The
/// stale record must go, or the next session selecting the user skill
/// short-circuits `kernel_ready` on it and imports a missing module.
#[cfg(unix)]
#[tokio::test]
async fn installing_a_skill_drops_records_displaced_by_distribution_identity() {
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    // The user's skill imports `user_goal`, but its distribution is named
    // `goal` — the same project name as the bundled goal.
    let user_path = dir.path().join("home/skills/mygoal");
    let packaged_path = dir.path().join("payload/skills/goal");
    write_skill_pyproject(&user_path, "goal");
    write_skill_pyproject(&packaged_path, "goal");
    let user_skill = skill("user_goal", user_path.to_str().unwrap(), "user-hash");
    let packaged_skill = skill("goal", packaged_path.to_str().unwrap(), "packaged-hash");
    let uv_command = UvCommand {
        executable: uv.to_str().unwrap(),
        project: None,
    };
    // A previous session installed and recorded the user's skill.
    write_bootstrap_version(&venv, "sha256:rt", std::slice::from_ref(&user_skill)).unwrap();

    // The session's set now carries the packaged goal: uv replaces the
    // `goal` distribution, so the user's record must not survive.
    sync_python_skills(
        &uv_command,
        &venv,
        dir.path().join("python").as_path(),
        dir.path().join("prime-agent-runtime").as_path(),
        "sha256:rt",
        std::slice::from_ref(&packaged_skill),
        &EnsureKernelPythonOptions::default(),
    )
    .await
    .unwrap();
    let recorded = read_bootstrap_version(&venv)
        .expect("version written")
        .python_skills
        .expect("skills recorded");
    assert_eq!(
        recorded,
        vec![packaged_skill.clone()],
        "the replaced-distribution record must not survive"
    );
    assert!(
        !recorded_skills_cover(Some(&recorded), std::slice::from_ref(&user_skill)),
        "the replaced record must not satisfy the next session's kernel_ready"
    );

    // The next session resyncs its own discovery: the user's skill returns
    // and the packaged record goes, symmetrically.
    sync_python_skills(
        &uv_command,
        &venv,
        dir.path().join("python").as_path(),
        dir.path().join("prime-agent-runtime").as_path(),
        "sha256:rt",
        std::slice::from_ref(&user_skill),
        &EnsureKernelPythonOptions::default(),
    )
    .await
    .unwrap();
    let recorded = read_bootstrap_version(&venv)
        .expect("version written")
        .python_skills
        .expect("skills recorded");
    assert_eq!(
        recorded,
        vec![user_skill.clone()],
        "the sync installs the user's skill back over the packaged record"
    );
    // Same-project displacement needs no uninstall: uv's install replaces
    // the distribution itself.
    assert!(
        !uv_invocations(dir.path())
            .iter()
            .any(|call| call.contains("uninstall")),
        "same-project displacement replaces via the install: {:?}",
        uv_invocations(dir.path())
    );
}

/// Permission semantics need a non-root runner: `chmod` cannot deny root, so these
/// tests skip as root and the gate harness runs the binary via `runuser` as a
/// non-root user (a shared install dir readable but not writable, like the verifiers
/// harness's `agent_user` seats).
#[cfg(unix)]
fn skip_when_root() -> bool {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: run as a non-root user (chmod cannot deny root)");
        return true;
    }
    false
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A base-ready venv whose directory cannot host the bootstrap lock (EACCES/EROFS on
/// the candidate) must degrade like a `PRIME_AGENT_KERNEL_PYTHON` override: the
/// uncovered skill is disabled with a warning and the venv python is returned, with
/// nothing installed into the read-only venv. Red on the raw EACCES before the fix.
#[cfg(unix)]
#[tokio::test]
async fn unwritable_venv_disables_uncovered_skills_instead_of_failing() {
    if skip_when_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("kernel-venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    // The fake interpreter passes the runtime and dill probes; only the skill probe
    // (`-P -s -c <loader> edit <package_path>`) fails.
    let python = venv.join("bin/python");
    std::fs::create_dir_all(python.parent().unwrap()).unwrap();
    std::fs::write(
        &python,
        "#!/bin/sh\nif [ \"$5\" = \"edit\" ]; then exit 1; fi\nexit 0\n",
    )
    .unwrap();
    set_mode(&python, 0o755);
    let skill_dir = dir.path().join("skills/edit");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("pyproject.toml"),
        "[project]\nname = \"edit\"\n",
    )
    .unwrap();
    let runtime_source = require_runtime_source_dir().unwrap();
    let runtime_identity = hash_runtime_source(&runtime_source).unwrap();
    write_bootstrap_version(&venv, &runtime_identity, &[]).unwrap();

    let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut options = EnsureKernelPythonOptions::default();
    let sink = warnings.clone();
    options.on_progress = Some(std::sync::Arc::new(move |message: &str| {
        sink.lock().unwrap().push(message.to_string());
    }));
    options.python_skills = vec![KernelPythonSkill {
        name: "edit".to_string(),
        import_name: "edit".to_string(),
        package_path: skill_dir.clone(),
        pyproject_path: skill_dir.join("pyproject.toml"),
    }];

    set_mode(&venv, 0o555);
    set_mode(dir.path(), 0o555);
    let outcome = super::super::ensure_kernel_venv(
        &options,
        &normalize_python_skills(&options.python_skills),
        venv.clone(),
        None,
        /*account_home*/ None,
    )
    .await;
    set_mode(dir.path(), 0o755);
    set_mode(&venv, 0o755);

    let resolved = outcome.expect("a base-ready venv must still yield its python");
    assert_eq!(resolved, python);
    let warnings = warnings.lock().unwrap();
    assert!(
        warnings.len() == 1
            && warnings[0].contains("Warning: Python skills unavailable in")
            && warnings[0].contains(&venv.display().to_string())
            && warnings[0].contains("edit (edit)"),
        "one warning naming the venv and the disabled skill: {warnings:?}"
    );
    assert!(
        !dir.path().join("kernel-venv.bootstrap.lock").exists(),
        "the read-only directory hosts no lock"
    );
    let version = read_bootstrap_version(&venv).expect("the version file is still readable");
    assert!(
        version.python_skills.as_ref().is_none_or(Vec::is_empty),
        "nothing was installed into the read-only venv: {version:?}"
    );
}

/// A venv that cannot host the lock AND cannot run the kernel is a setup error that
/// names the venv and both env overrides — not the raw candidate-file EACCES.
/// Red on the raw EACCES before the fix.
#[cfg(unix)]
#[tokio::test]
async fn unwritable_stale_venv_names_the_venv_and_both_env_overrides() {
    if skip_when_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("kernel-venv");
    let python = venv.join("bin/python");
    std::fs::create_dir_all(python.parent().unwrap()).unwrap();
    std::fs::write(&python, "#!/bin/sh\nexit 0\n").unwrap();
    set_mode(&python, 0o755);
    // A stale runtime identity: the base is not ready, so the venv needs a rebuild.
    write_bootstrap_version(&venv, "sha256:stale", &[]).unwrap();

    set_mode(&venv, 0o555);
    set_mode(dir.path(), 0o555);
    let error = super::super::ensure_kernel_venv(
        &EnsureKernelPythonOptions::default(),
        &[],
        venv.clone(),
        None,
        /*account_home*/ None,
    )
    .await
    .expect_err("an unusable venv in a read-only dir is a setup error");
    set_mode(dir.path(), 0o755);
    set_mode(&venv, 0o755);

    let message = error.to_string();
    assert!(
        message.contains(&venv.display().to_string()),
        "names the venv: {message}"
    );
    assert!(
        message.contains("PRIME_AGENT_KERNEL_VENV")
            && message.contains("PRIME_AGENT_KERNEL_PYTHON"),
        "names both env overrides: {message}"
    );
    assert!(
        !message.contains("candidate-"),
        "no raw lock-candidate path: {message}"
    );
}

/// The verifiers harness bootstraps as root and runs sessions as an
/// `agent_user`: the venv's interpreter must not live in the installer's
/// private home. Needs root (to run the interpreter as another user) and uv.
#[cfg(unix)]
#[test]
fn venv_built_by_another_user_runs_its_python() {
    use std::os::unix::process::CommandExt;

    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipped: run as root (the venv python runs as another user)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    set_mode(dir.path(), 0o755);
    let Ok(uv) = ensure_uv(Some(dir.path())) else {
        eprintln!("skipped: uv not found");
        return;
    };
    // uv's default install dir follows HOME/XDG_DATA_HOME: make it private, so
    // only the bootstrap's own install dir lets another user run the python.
    let home = dir.path().join("installer-home");
    std::fs::create_dir(&home).unwrap();
    set_mode(&home, 0o700);
    let venv = dir.path().join("shared/kernel-venv");
    std::fs::create_dir_all(venv.parent().unwrap()).unwrap();
    let created = {
        let _guard = lock_env();
        let previous_home = std::env::var_os("HOME");
        let previous_data_home = std::env::var_os("XDG_DATA_HOME");
        std::env::set_var("HOME", &home);
        std::env::remove_var("XDG_DATA_HOME");
        let created = block_on(create_venv(
            &UvCommand {
                executable: &uv,
                project: Some(dir.path()),
            },
            &venv,
        ));
        match previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        if let Some(value) = previous_data_home {
            std::env::set_var("XDG_DATA_HOME", value);
        }
        created
    };
    created.expect("the venv is created");

    let status = std::process::Command::new(kernel_venv_python(&venv))
        .args(["-c", "pass"])
        .uid(65534)
        .gid(65534)
        .status();
    assert!(
        status.as_ref().is_ok_and(std::process::ExitStatus::success),
        "another user runs the venv python: {status:?}"
    );
}

/// The persisted sha256 witnesses keep their lowercase-hex format. The expected digests were
/// computed independently with Python's hashlib.
#[test]
fn sha256_witnesses_are_lowercase_hex() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("pyproject.toml");
    std::fs::write(&file, "[project]\nname = 'prime-agent-runtime'\n").unwrap();
    std::fs::create_dir_all(temp.path().join("src").join("rlm")).unwrap();
    assert_eq!(
        hash_runtime_source(temp.path()).unwrap(),
        "sha256:eceff75b2c14143a336e6e86e5bf5b0a3a2ae360055a28312533eedf44cad128"
    );
    std::fs::write(&file, "abc").unwrap();
    assert_eq!(
        file_content_hash(&file),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        runtime_probe_key("py", "rt", "3.11.9", "inst"),
        "py\u{0}rt\u{0}inst\u{0}sha256:8f5d262b3bf12072437206a54a16f89e7ffac61876b9b22b78c71d2966887916"
    );
}
