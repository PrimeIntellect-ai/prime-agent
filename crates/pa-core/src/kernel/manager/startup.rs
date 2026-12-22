//! Startup and child wiring: kernel process spawn, python resolution, stderr
//! capture, and readiness handshake.

use super::{
    anyhow, live_kernels, lock, oneshot, orphan_journal, parse_event, Arc, AsyncReadExt, BufReader,
    ChildHandle, Duration, ExitInfo, HashMap, Inner, KernelShutdownOptions, KernelStartOptions,
    Lifecycle, MemoSlot, Mutex, Ordering, Signal, Starting, StderrLog, Write,
    KERNEL_STDERR_LOG_BUDGET_MARKER, MAX_KERNEL_STDERR_CHARS, MAX_KERNEL_STDERR_LOG_BYTES,
    MAX_PROTOCOL_LINE_BYTES, READY_TIMEOUT_MS, REPL_PROTOCOL_VERSION,
};

impl Inner {
    /// True when a teardown (or newer start) superseded the start that
    /// captured `generation`.
    pub(crate) fn start_stale(&self, generation: u64) -> bool {
        lock(&self.guarded).lifecycle.generation() != generation
    }

    /// Child stderr tail for error messages: at most the last 1024 chars.
    fn stderr_tail(&self, limit: usize) -> String {
        let stderr = lock(&self.guarded).kernel_stderr.clone();
        let chars: Vec<char> = stderr.chars().collect();
        let start = chars.len().saturating_sub(limit);
        chars[start..].iter().collect()
    }

    /// Append raw kernel stderr text to the diagnostics tail (last 8 KiB).
    fn append_kernel_stderr_text(&self, text: &str) {
        let mut g = lock(&self.guarded);
        g.kernel_stderr.push_str(text);
        if g.kernel_stderr.len() > MAX_KERNEL_STDERR_CHARS {
            let chars: Vec<char> = g.kernel_stderr.chars().collect();
            let start = chars.len().saturating_sub(MAX_KERNEL_STDERR_CHARS);
            g.kernel_stderr = chars[start..].iter().collect();
        }
    }

    /// Append one `[kernel]`-prefixed diagnostic line.
    pub(crate) fn append_diagnostic(&self, message: &str) {
        let line = if message.ends_with('\n') {
            format!("[kernel] {message}")
        } else {
            format!("[kernel] {message}\n")
        };
        self.append_kernel_stderr_text(&line);
    }

    /// Open (and rotate when oversized) the kernel stderr log. The write budget is the file's
    /// remaining capacity.
    fn open_stderr_log(&self) -> Option<Arc<Mutex<StderrLog>>> {
        let path = self.options.stderr_log_path.as_ref()?;
        match self.open_stderr_log_at(path) {
            Ok(log) => Some(log),
            Err(error) => {
                self.append_diagnostic(&format!("cannot open kernel stderr log: {error}"));
                None
            }
        }
    }

    fn open_stderr_log_at(&self, path: &std::path::Path) -> anyhow::Result<Arc<Mutex<StderrLog>>> {
        if let Some(parent) = path.parent() {
            // Owner-only directory, matching the other private session
            // artifacts the kernel manager creates.
            crate::platform::perms::create_dir_all_private(parent)?;
        }
        let mut size = path.metadata().map_or(0, |m| m.len());
        if size > MAX_KERNEL_STDERR_LOG_BYTES {
            let old = path.with_extension("log.old");
            // Tighten before the move: a renamed log keeps its mode, and the
            // rotated file holds the exception payloads worth protecting.
            if let Err(error) = crate::platform::perms::restrict_file(path) {
                self.append_diagnostic(&format!("cannot rotate kernel stderr log: {error}"));
            } else {
                let _ = std::fs::remove_file(&old);
                match std::fs::rename(path, &old) {
                    Ok(()) => size = 0,
                    Err(error) => {
                        // A failed rotation must not cost the log: keep appending.
                        self.append_diagnostic(&format!(
                            "cannot rotate kernel stderr log: {error}"
                        ));
                    }
                }
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        // Owner-only file bits on create; kernel stderr can carry exception payloads.
        crate::platform::perms::set_private_mode(&mut options);
        let file = options.open(path)?;
        // Exact bits despite the umask; tightens a pre-existing loose log.
        crate::platform::perms::restrict_open_file(&file)?;
        Ok(Arc::new(Mutex::new(StderrLog {
            file,
            budget: MAX_KERNEL_STDERR_LOG_BYTES.saturating_sub(size),
        })))
    }

    /// The Python interpreter this kernel runs on: the explicit option when
    /// present, else the auto-bootstrapped kernel venv.
    async fn resolve_python(
        self: &Arc<Self>,
        options: &KernelStartOptions,
    ) -> anyhow::Result<std::path::PathBuf> {
        if let Some(python) = &self.options.python {
            return Ok(python.clone());
        }
        if let Some(cached) = lock(&self.resolved_python).clone() {
            return Ok(cached);
        }
        let progress = options.on_bootstrap_progress.clone();
        let skills = self.options.python_skills.clone();
        let python = crate::kernel::bootstrap::ensure_kernel_python_for_project(
            crate::kernel::bootstrap::EnsureKernelPythonOptions {
                python_skills: skills,
                on_progress: progress,
            },
            self.options
                .cwd
                .clone()
                .or_else(|| std::env::current_dir().ok()),
        )
        .await?;
        *lock(&self.resolved_python) = Some(python.clone());
        Ok(python)
    }

    /// Start an idle kernel and run the startup; a no-op unless idle.
    pub(crate) async fn do_start(
        self: &Arc<Self>,
        options: &KernelStartOptions,
    ) -> anyhow::Result<()> {
        let slot = {
            let mut g = lock(&self.guarded);
            match g.lifecycle.current() {
                Lifecycle::Idle => {}
                Lifecycle::Starting(_)
                | Lifecycle::Running
                | Lifecycle::ShuttingDown { .. }
                | Lifecycle::Discarding
                | Lifecycle::Defunct => return Ok(()),
            }
            let slot = MemoSlot::new();
            g.lifecycle.transition(Lifecycle::starting(slot.clone()));
            slot
        };
        self.run_start(options, &slot).await
    }

    /// Run the startup `slot` belongs to and settle the slot for every joined caller.
    pub(super) async fn run_start(
        self: &Arc<Self>,
        options: &KernelStartOptions,
        slot: &Arc<MemoSlot>,
    ) -> anyhow::Result<()> {
        let result = self.spawn_and_handshake(options).await;
        slot.finish(result.as_ref().err().map(|e| anyhow!("{e:#}")));
        if result.is_err() {
            if let Some(Starting { start, .. }) = lock(&self.guarded).lifecycle.starting_mut() {
                if start
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, slot))
                {
                    *start = None;
                }
            }
        }
        result
    }

    /// Resolve the interpreter, spawn `python -m rlm.repl`, complete the protocol
    /// handshake, and mark the kernel running.
    async fn spawn_and_handshake(
        self: &Arc<Self>,
        options: &KernelStartOptions,
    ) -> anyhow::Result<()> {
        // Tracked from the moment startup begins so cleanup can dispose a
        // kernel that is still booting.
        live_kernels::add(self);

        let python = match self.resolve_python(options).await {
            Ok(python) => python,
            Err(error) => {
                if self.start_stale(self.current_generation()) {
                    // Never touch a newer start's state.
                    return Err(error);
                }
                live_kernels::remove(self);
                let mut g = lock(&self.guarded);
                if !g.lifecycle.is_shut_down() {
                    g.lifecycle.transition(Lifecycle::Idle);
                }
                return Err(error);
            }
        };
        let generation = self.current_generation();
        if self.start_stale(generation) {
            return Err(anyhow!("Kernel start superseded"));
        }
        if lock(&self.guarded).lifecycle.is_shut_down() {
            return Err(anyhow!("Kernel was disposed during startup"));
        }

        let cwd = self.options.cwd.clone();
        let env = kernel_spawn_env(&self.options.env);
        let mut command = tokio::process::Command::new(&python);
        command
            // `-m` otherwise prepends the project cwd to sys.path, allowing
            // a repository's `rlm` to run before a prompt.
            .args(["-P", "-s", "-m", "rlm.repl"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Hidden window on Windows (TS `spawnHidden`); the kernel stays in
        // this process's group - its lifecycle is supervised directly.
        crate::platform::process::set_no_window(command.as_std_mut());
        if let Some(cwd) = &cwd {
            command.current_dir(cwd);
        }
        command.env_clear().envs(env);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                // Fail a pending start promptly instead of riding out the ready timeout. The
                // interpreter itself failed to launch, so the memoized runtime-ready result
                // is stale.
                crate::kernel::bootstrap::invalidate_runtime_probe_cache();
                self.append_diagnostic(&format!("spawn error: {error}"));
                lock(&self.guarded).lifecycle.transition(Lifecycle::Defunct);
                live_kernels::remove(self);
                self.cleanup_resources(Signal::Term);
                return Err(anyhow!(
                    "failed to spawn kernel python {}: {error}",
                    python.display()
                ));
            }
        };
        let pid = child.id().map_or(-1, |p| p as i32);
        orphan_journal::record_orphan_process_state(pid, true);
        let (ready_tx, ready_rx) = oneshot::channel::<anyhow::Result<i64>>();
        if let Some(starting) = lock(&self.guarded).lifecycle.starting_mut() {
            starting.ready_tx = Some(ready_tx);
        }
        self.wire_child(child, generation);

        let protocol = match self.wait_for_ready(ready_rx, generation).await {
            Ok(protocol) => protocol,
            Err(error) => {
                if self.start_stale(generation) {
                    // Never tear down a newer start's kernel.
                    return Err(error);
                }
                // The child died or never reached ready, so the memoized runtime-ready
                // result is stale: drop it and let a startup retry re-probe.
                crate::kernel::bootstrap::invalidate_runtime_probe_cache();
                let can_retry_startup = !lock(&self.guarded).lifecycle.is_shut_down();
                // Only the call that performed the cleanup may resurrect to
                // idle; a concurrent kill()/teardown owns the state otherwise.
                let performed = self
                    .perform_shutdown(KernelShutdownOptions::default())
                    .await;
                if performed && can_retry_startup {
                    lock(&self.guarded).lifecycle.transition(Lifecycle::Idle);
                }
                return Err(error);
            }
        };
        if self.start_stale(generation) {
            return Err(anyhow!("Kernel start superseded"));
        }
        let startup_error = match lock(&self.guarded).lifecycle.current() {
            Lifecycle::Starting(starting) => starting.protocol_error.clone(),
            Lifecycle::Idle
            | Lifecycle::Running
            | Lifecycle::ShuttingDown { .. }
            | Lifecycle::Discarding
            | Lifecycle::Defunct => None,
        };
        if let Some(startup_error) = startup_error {
            return Err(anyhow!("{startup_error}"));
        }
        if protocol != REPL_PROTOCOL_VERSION as i64 {
            // A stale runtime passed a memoized probe's key but speaks the
            // wrong protocol: the memo is stale, so a retry re-probes.
            crate::kernel::bootstrap::invalidate_runtime_probe_cache();
            return Err(anyhow!(
                "Kernel runtime speaks protocol {protocol}, expected {REPL_PROTOCOL_VERSION}. \
                 Update prime-agent-runtime in the kernel Python (PRIME_AGENT_KERNEL_PYTHON) to match this prime-agent."
            ));
        }
        {
            let mut g = lock(&self.guarded);
            // A teardown that landed during the handshake owns the kernel now.
            let starting = g.lifecycle.generation() == generation
                && match g.lifecycle.current() {
                    Lifecycle::Starting(_) => true,
                    Lifecycle::Idle
                    | Lifecycle::Running
                    | Lifecycle::ShuttingDown { .. }
                    | Lifecycle::Discarding
                    | Lifecycle::Defunct => false,
                };
            if !starting {
                return Err(anyhow!("Kernel was disposed during startup"));
            }
            g.lifecycle.transition(Lifecycle::Running);
            // The freshness memo describes the namespace of the kernel that committed it: a freshly
            // started kernel has no committed description yet.
            g.capture_freshness = None;
            g.freshness_epoch += 1;
        }
        Ok(())
    }

    pub(crate) fn current_generation(&self) -> u64 {
        lock(&self.guarded).lifecycle.generation()
    }

    /// Wire the spawned child: protocol reader, stderr tail + log, and the
    /// exit watcher that settles the manager when the process dies.
    fn wire_child(self: &Arc<Self>, mut child: tokio::process::Child, generation: u64) {
        let pid = child.id().map_or(-1, |p| p as i32);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let (exit_tx, exit_rx) = tokio::sync::watch::channel::<Option<ExitInfo>>(None);
        *lock(&self.child) = Some(ChildHandle {
            pid,
            stdin: stdin.clone(),
            exit_rx,
        });

        if let Some(stdout) = stdout {
            // Weak,: the readers stay blocked on the child's pipes, so a strong handle would
            // outlive every manager clone (#232: a dropped session leaked its live kernel).
            let inner = Arc::downgrade(self);
            let stdin_for_error = stdin;
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                // A poisoned child's residue must not grow the buffer again before the protocol
                // repair kills it: keep draining the pipe and discard.
                let mut poisoned = false;
                let mut buffered: Vec<u8> = Vec::new();
                let mut chunk = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if poisoned {
                                continue;
                            }
                            // `buffered` keeps only the newline-free tail of earlier reads, so only
                            // the new bytes can hold a newline.
                            let mut scan_from = buffered.len();
                            buffered.extend_from_slice(&chunk[..n]);
                            if buffered.len() > MAX_PROTOCOL_LINE_BYTES {
                                poisoned = true;
                                buffered.clear();
                                let Some(inner) = inner.upgrade() else {
                                    break;
                                };
                                inner.fail_protocol_frame(
                                    generation,
                                    &format!(
                                        "oversized protocol line: exceeds {MAX_PROTOCOL_LINE_BYTES} bytes"
                                    ),
                                );
                                continue;
                            }
                            // Consume by offset and drain the prefix once per read: per-frame
                            // drains would shift the tail each iteration (quadratic copying).
                            let mut consumed = 0;
                            while let Some(rel) =
                                buffered[scan_from..].iter().position(|&b| b == b'\n')
                            {
                                let end = scan_from + rel;
                                let Ok(trimmed) = std::str::from_utf8(&buffered[consumed..end])
                                else {
                                    poisoned = true;
                                    buffered.clear();
                                    if let Some(inner) = inner.upgrade() {
                                        inner.fail_protocol_frame(
                                            generation,
                                            "invalid UTF-8 in kernel protocol frame",
                                        );
                                    }
                                    consumed = 0;
                                    break;
                                };
                                consumed = end + 1;
                                scan_from = consumed;
                                // Large blank protocol lines are normally ASCII. Strip their
                                // bytes before Unicode trimming, retaining the Unicode fallback
                                // without decoding every byte of a multi-MiB ASCII padding line.
                                if trimmed.trim_ascii().trim().is_empty() {
                                    continue;
                                }
                                let Some(inner) = inner.upgrade() else {
                                    return;
                                };
                                match parse_event(trimmed) {
                                    Ok(event) => inner.handle_event(event),
                                    Err(reason) => {
                                        let _ = stdin_for_error;
                                        inner.fail_protocol_frame(generation, &reason);
                                    }
                                }
                            }
                            buffered.drain(..consumed);
                        }
                    }
                }
            });
        }

        if let Some(stderr) = stderr {
            // Weak like the stdout reader (same drop semantics), upgraded
            // per chunk; the log file drains to EOF regardless.
            let inner = Arc::downgrade(self);
            let log = self.open_stderr_log();
            // Keep the host-side handle so teardown drops its reference; the
            // reader task's handle closes the file when the stream ends.
            (*lock(&self.stderr_log)).clone_from(&log);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut pending: Vec<u8> = Vec::new();
                let mut buffer = [0u8; 4096];
                // Incremental UTF-8 decoding: a chunk boundary can split a
                // multi-byte character, so only complete sequences surface.
                let decode = |pending: &mut Vec<u8>| {
                    let text = String::from_utf8_lossy(pending);
                    let decoded = text.into_owned();
                    pending.clear();
                    decoded
                };
                loop {
                    match reader.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&buffer[..n]);
                            let decoded = decode(&mut pending);
                            let Some(inner) = inner.upgrade() else {
                                break;
                            };
                            inner.append_kernel_stderr_text(&decoded);
                            if let Some(log) = &log {
                                let mut log = lock(log);
                                if log.budget >= n as u64 {
                                    let _ = log.file.write_all(&buffer[..n]);
                                    let _ = log.file.flush();
                                    log.budget -= n as u64;
                                } else if log.budget > 0 {
                                    let _ = log
                                        .file
                                        .write_all(KERNEL_STDERR_LOG_BUDGET_MARKER.as_bytes());
                                    let _ = log.file.flush();
                                    log.budget = 0;
                                }
                            }
                        }
                    }
                }
                if let Some(inner) = inner.upgrade() {
                    if !pending.is_empty() {
                        inner.append_kernel_stderr_text(&decode(&mut pending));
                    }
                    // Both the natural EOF and the kill path end here; the ready
                    // handshake waits on this notification for the final tail.
                    inner.stderr_closed_flag.store(true, Ordering::SeqCst);
                    inner.stderr_closed.notify_waiters();
                }
            });
        }

        // Weak like the readers: the watcher stays blocked on the child's exit for the kernel's
        // whole life.
        let inner = Arc::downgrade(self);
        tokio::spawn(async move {
            let exit = match child.wait().await {
                Ok(status) => ExitInfo {
                    code: status.code(),
                    #[cfg(unix)]
                    signal: unix_signal_of(status),
                    #[cfg(not(unix))]
                    signal: None,
                },
                Err(_) => ExitInfo {
                    code: None,
                    signal: None,
                },
            };
            let _ = exit_tx.send(Some(exit));
            let Some(inner) = inner.upgrade() else {
                return;
            };
            if inner.start_stale(generation) {
                return;
            }
            // append_diagnostic re-locks `guarded`, so it must run OUTSIDE
            // this lock scope (a std Mutex is not reentrant).
            let (was_live, owned_elsewhere) = {
                let mut g = lock(&inner.guarded);
                // An in-flight graceful shutdown() owns this exit: it runs cleanup itself.
                let (was_live, owned_elsewhere) = if g.lifecycle.graceful_shutdown_in_flight() {
                    (false, true)
                } else {
                    match g.lifecycle.current() {
                        // A protocol repair is killing this child; kill_child_to_idle runs
                        // cleanup and settles the state itself.
                        Lifecycle::Discarding => (false, true),
                        Lifecycle::Idle | Lifecycle::Starting(_) | Lifecycle::Running => {
                            (true, false)
                        }
                        Lifecycle::ShuttingDown { .. } | Lifecycle::Defunct => (false, false),
                    }
                };
                if !owned_elsewhere {
                    g.lifecycle.transition(Lifecycle::Defunct);
                }
                (was_live, owned_elsewhere)
            };
            if was_live {
                inner.append_diagnostic(&format!(
                    "unexpected exit code={} signal={}",
                    exit.code.map_or("null".to_string(), |c| c.to_string()),
                    exit.signal.map_or("null".to_string(), |s| s.to_string()),
                ));
            }
            live_kernels::remove(&inner);
            if owned_elsewhere {
                return;
            }
            inner.cleanup_resources(Signal::Term);
        });
    }

    /// The protocol handshake: the runtime's `ready` frame, the child dying
    /// first, or the 30-second ceiling — whichever comes first.
    async fn wait_for_ready(
        &self,
        ready_rx: oneshot::Receiver<anyhow::Result<i64>>,
        generation: u64,
    ) -> anyhow::Result<i64> {
        let mut ready_rx = ready_rx;
        let mut exit_rx = lock(&self.child)
            .as_ref()
            .map(|c| c.exit_rx.clone())
            .ok_or_else(|| anyhow!("Kernel ready state is missing"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(READY_TIMEOUT_MS);
        let mut protocol = None;
        while protocol.is_none() {
            let timeout = tokio::time::sleep_until(deadline);
            tokio::select! {
                ready = &mut ready_rx => {
                    match ready {
                        Ok(Ok(value)) => protocol = Some(value),
                        Ok(Err(error)) => return Err(error),
                        // Dropped only by teardown, which resolves the wait itself.
                        Err(_) => return Err(anyhow!("Kernel ready state is missing")),
                    }
                }
                _ = exit_rx.changed() => {
                    if exit_rx.borrow().is_some() {
                        // Final stderr chunks can still be in flight; wait for
                        // the drained pipe (the ready deadline still bounds it).
                        let stderr_drain = async {
                            loop {
                                if self.stderr_closed_flag.load(Ordering::SeqCst) {
                                    return;
                                }
                                self.stderr_closed.notified().await;
                            }
                        };
                        tokio::select! {
                            () = stderr_drain => {}
                            () = tokio::time::sleep_until(deadline) => {}
                        }
                        let tail = self.stderr_tail(1024);
                        return Err(anyhow!("Kernel exited before ready. stderr:\n{}", if tail.is_empty() { "(empty)".to_string() } else { tail }));
                    }
                }
                () = timeout => {
                    let tail = self.stderr_tail(1024);
                    return Err(anyhow!("Kernel did not become ready within {READY_TIMEOUT_MS}ms. stderr tail:\n{}", if tail.is_empty() { "(empty)".to_string() } else { tail }));
                }
            }
        }
        let _ = generation;
        Ok(protocol.expect("loop only exits with a protocol value"))
    }
}

/// The kernel child's env (TS repl-manager.ts:374-385): the worker env plus
/// the provisioner's env, with UTF-8 mode forced on Windows (`CPython` must
/// read UTF-8 regardless of the active legacy code page, overriding any
/// provisioner-provided `PYTHONUTF8`) and the owner pid the runtime journals
/// its process groups under.
fn kernel_spawn_env(
    options_env: &HashMap<String, String>,
) -> HashMap<std::ffi::OsString, std::ffi::OsString> {
    let mut env: HashMap<std::ffi::OsString, std::ffi::OsString> = std::env::vars_os().collect();
    for (key, value) in options_env {
        #[cfg(windows)]
        env.retain(|name, _| !name.to_string_lossy().eq_ignore_ascii_case(key));
        env.insert(key.into(), value.into());
    }
    #[cfg(windows)]
    {
        env.retain(|name, _| !name.to_string_lossy().eq_ignore_ascii_case("PYTHONUTF8"));
        env.insert("PYTHONUTF8".into(), "1".into());
    }
    env.insert(
        "PRIME_AGENT_KERNEL_OWNER_PID".into(),
        std::process::id().to_string().into(),
    );
    crate::kernel::python_env::sanitize_python_env(&mut env);
    env
}

#[cfg(unix)]
fn unix_signal_of(status: std::process::ExitStatus) -> Option<i32> {
    crate::platform::process::termination_signal(&status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::manager::ReplKernelManager;
    use crate::kernel::shared::KernelManagerOptions;

    fn manager() -> ReplKernelManager {
        ReplKernelManager::new(KernelManagerOptions::default())
    }

    #[test]
    fn kernel_spawn_drops_python_overrides_after_applying_options() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let trusted = root.path().join("trusted");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&trusted).unwrap();
        let options = HashMap::from([
            (
                "PYTHONPATH".to_string(),
                std::env::join_paths([std::path::Path::new("."), &project, &trusted])
                    .unwrap()
                    .into_string()
                    .unwrap(),
            ),
            (
                "PYTHONHOME".to_string(),
                project.to_string_lossy().into_owned(),
            ),
            (
                "PYTHONUSERBASE".to_string(),
                project.to_string_lossy().into_owned(),
            ),
        ]);

        let env = kernel_spawn_env(&options);
        assert!(!env.contains_key(std::ffi::OsStr::new("PYTHONPATH")));
        assert!(!env.contains_key(std::ffi::OsStr::new("PYTHONHOME")));
        assert!(!env.contains_key(std::ffi::OsStr::new("PYTHONUSERBASE")));
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pa-stderr-perms-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(windows)]
    #[test]
    fn kernel_spawn_env_forces_utf8_mode() {
        let mut options_env = HashMap::new();
        options_env.insert("pythonutf8".to_string(), "0".to_string());
        let env = kernel_spawn_env(&options_env);
        assert_eq!(
            env.get(std::ffi::OsStr::new("PYTHONUTF8"))
                .and_then(|value| value.to_str()),
            Some("1")
        );
        assert_eq!(
            env.get(std::ffi::OsStr::new("PRIME_AGENT_KERNEL_OWNER_PID"))
                .and_then(|value| value.to_str()),
            Some(std::process::id().to_string().as_str())
        );
    }

    #[test]
    fn kernel_stderr_log_is_owner_only() {
        let root = temp_root("create");
        let path = root.join("artifacts").join("kernel-stderr.log");
        let log = manager()
            .inner
            .open_stderr_log_at(&path)
            .expect("stderr log opens");
        drop(log);
        #[cfg(unix)]
        {
            assert_eq!(
                crate::platform::perms::file_mode(&path),
                Some(crate::platform::perms::PRIVATE_FILE_MODE)
            );
            assert_eq!(
                crate::platform::perms::file_mode(path.parent().expect("parent")),
                Some(crate::platform::perms::PRIVATE_DIR_MODE)
            );
        }
        #[cfg(not(unix))]
        assert!(path.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kernel_stderr_log_rotation_tightens_a_world_readable_log() {
        use std::io::Write;

        let root = temp_root("rotate");
        let path = root.join("kernel-stderr.log");
        std::fs::create_dir_all(&root).expect("dir");
        let mut loose = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .expect("loose log");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = loose.set_permissions(std::fs::Permissions::from_mode(0o644));
        }
        loose
            .write_all(&vec![0u8; (MAX_KERNEL_STDERR_LOG_BYTES + 1) as usize])
            .expect("fill");
        drop(loose);
        let log = manager()
            .inner
            .open_stderr_log_at(&path)
            .expect("stderr log opens");
        drop(log);
        #[cfg(unix)]
        {
            let old = path.with_extension("log.old");
            assert_eq!(
                crate::platform::perms::file_mode(&old),
                Some(crate::platform::perms::PRIVATE_FILE_MODE),
                "the rotated file holds the historical exception payloads"
            );
            assert_eq!(
                crate::platform::perms::file_mode(&path),
                Some(crate::platform::perms::PRIVATE_FILE_MODE),
                "the fresh log is tightened despite a loose predecessor"
            );
        }
        #[cfg(not(unix))]
        assert!(path.with_extension("log.old").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
