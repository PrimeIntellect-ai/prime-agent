use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::supervisor::Supervisor;

const TERM_GRACE: Duration = Duration::from_secs(2);
const KILL_VERIFY: Duration = Duration::from_secs(1);
const STOP_FORCE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReapTarget {
    pub(crate) pid: u32,
    pub(crate) start_id: Option<String>,
    pub(crate) worker_socket: Option<PathBuf>,
    pub(crate) kind: ReapKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReapKind {
    Worker,
    #[cfg(target_os = "linux")]
    Supervisor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReapOutcome {
    AlreadyGone,
    Term,
    Kill,
    Survived,
}

pub(crate) async fn reap_predecessors(supervisor: &Arc<Supervisor>) {
    let socket_path = supervisor.options.socket_path.clone();
    let protected: HashSet<u32> =
        protected_worker_pids(&supervisor.options.agent_dir, &socket_path);
    let mut targets = same_socket_worker_targets(&socket_path, &protected, None);
    targets.extend(same_socket_supervisor_targets(&socket_path));
    if targets.is_empty() {
        return;
    }
    supervisor.log_line(&format!(
        "boot reap: {} same-socket predecessor process(es) to clear",
        targets.len()
    ));
    let outcomes = futures::future::join_all(
        targets
            .iter()
            .map(|target| async move {
                let outcome = stop_target(target).await;
                supervisor.log_line(&format!(
                    "boot reap: {} pid {} (start id {:?}) - {:?}",
                    match target.kind {
                        ReapKind::Worker => "leftover worker",
                        #[cfg(target_os = "linux")]
                        ReapKind::Supervisor => "wedged supervisor",
                    },
                    target.pid,
                    target.start_id,
                    outcome
                ));
                (target.clone(), outcome)
            })
            .collect::<Vec<_>>(),
    )
    .await;
    for (target, outcome) in outcomes {
        if let (Some(socket), ReapOutcome::Term | ReapOutcome::Kill) =
            (&target.worker_socket, outcome)
        {
            if is_unix_socket_file(socket) {
                let _ = std::fs::remove_file(socket);
            }
        }
    }
}

pub(crate) async fn stop_process(pid: u32, start_id: Option<String>) -> ReapOutcome {
    stop_target_within(
        &ReapTarget {
            pid,
            start_id,
            worker_socket: None,
            kind: ReapKind::Worker,
        },
        TERM_GRACE,
        STOP_FORCE_TIMEOUT,
    )
    .await
}

pub(crate) async fn reap_abandoned_workers(supervisor: &Arc<Supervisor>, worker_id: &str) {
    let socket_path = supervisor.options.socket_path.clone();
    let mut protected = HashSet::new();
    for resident in supervisor.registry.list().await {
        let pid = resident.descriptor.lock().await.pid as u32;
        if pid != 0 {
            protected.insert(pid);
        }
    }
    let targets = same_socket_worker_targets(&socket_path, &protected, Some(worker_id));
    if targets.is_empty() {
        return;
    }
    supervisor.log_line(&format!(
        "give-up sweep: {} leftover process(es) of session worker {worker_id}",
        targets.len()
    ));
    let outcomes = futures::future::join_all(
        targets
            .iter()
            .map(|target| async move {
                let outcome = stop_target(target).await;
                supervisor.log_line(&format!(
                    "give-up sweep: leftover worker pid {} (start id {:?}) of {worker_id} - {:?}",
                    target.pid, target.start_id, outcome
                ));
                (target.clone(), outcome)
            })
            .collect::<Vec<_>>(),
    )
    .await;
    for (target, outcome) in outcomes {
        if let (Some(socket), ReapOutcome::Term | ReapOutcome::Kill) =
            (&target.worker_socket, outcome)
        {
            if is_unix_socket_file(socket) {
                let _ = std::fs::remove_file(socket);
            }
        }
    }
}

fn identity_current(target: &ReapTarget) -> bool {
    match &target.start_id {
        Some(expected) => {
            crate::lease::get_process_start_id(target.pid).as_deref() == Some(expected.as_str())
        }
        None => false,
    }
}

async fn stop_target(target: &ReapTarget) -> ReapOutcome {
    stop_target_within(target, TERM_GRACE, KILL_VERIFY).await
}

struct PidfdGuard(i32);

impl Drop for PidfdGuard {
    fn drop(&mut self) {
        pa_core::platform::process::close_pidfd(self.0);
    }
}

async fn stop_target_within(
    target: &ReapTarget,
    term_grace: Duration,
    kill_verify: Duration,
) -> ReapOutcome {
    match pa_core::platform::process::open_pidfd(target.pid) {
        Ok(pidfd) => {
            let pidfd = PidfdGuard(pidfd);
            escalate(
                target,
                |signal| pa_core::platform::process::pidfd_signal(pidfd.0, signal),
                term_grace,
                kill_verify,
            )
            .await
        }
        Err(error) if cfg!(unix) && error.kind() == std::io::ErrorKind::Unsupported => {
            escalate(
                target,
                |signal| {
                    if identity_current(target) {
                        let _ = pa_core::platform::process::kill_pid(target.pid as i32, signal);
                    }
                    true
                },
                term_grace,
                kill_verify,
            )
            .await
        }
        Err(_) => {
            if identity_current(target)
                && crate::lease::is_process_alive(target.pid).unwrap_or(false)
            {
                ReapOutcome::Survived
            } else {
                ReapOutcome::AlreadyGone
            }
        }
    }
}

async fn escalate(
    target: &ReapTarget,
    signal: impl Fn(pa_core::platform::process::Signal) -> bool,
    term_grace: Duration,
    kill_verify: Duration,
) -> ReapOutcome {
    if !identity_current(target) || !crate::lease::is_process_alive(target.pid).unwrap_or(false) {
        return ReapOutcome::AlreadyGone;
    }
    if signal(pa_core::platform::process::Signal::Term) {
        if await_gone(target, term_grace).await {
            return ReapOutcome::Term;
        }
        if signal(pa_core::platform::process::Signal::Kill) && await_gone(target, kill_verify).await
        {
            return ReapOutcome::Kill;
        }
    }
    ReapOutcome::Survived
}

async fn await_gone(target: &ReapTarget, budget: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if !identity_current(target) || !crate::lease::is_process_alive(target.pid).unwrap_or(false)
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(target_os = "linux")]
fn same_socket_worker_targets(
    socket_path: &Path,
    protected: &HashSet<u32>,
    active_session: Option<&str>,
) -> Vec<ReapTarget> {
    let socket = normalize_socket_spelling(socket_path);
    let mut targets = Vec::new();
    for pid in numeric_proc_entries() {
        if pid == std::process::id() || protected.contains(&pid) {
            continue;
        }
        let start_id = crate::lease::get_process_start_id(pid);
        if let Some(active_session) = active_session {
            if !proc_environ_names_active_session(pid, active_session) {
                continue;
            }
        }
        let Some(argv) = read_proc_argv(pid) else {
            continue;
        };
        if !is_worker_argv(&argv) {
            continue;
        }
        if !exe_is_product_binary(pid) {
            continue;
        }
        let Some(environ) = read_proc_environ(pid) else {
            continue;
        };
        if !environ.iter().any(|entry| {
            entry
                .strip_prefix(&format!("{}=", crate::worker::WORKER_SUPERVISOR_SOCKET_ENV))
                .is_some_and(|value| socket_spelling_of(pid, value) == socket)
        }) {
            continue;
        }
        if crate::lease::get_process_start_id(pid).as_deref() != start_id.as_deref() {
            continue;
        }
        let worker_socket = environ
            .iter()
            .find_map(|entry| entry.strip_prefix(&format!("{}=", crate::worker::WORKER_SOCKET_ENV)))
            .filter(|path| is_our_worker_socket(path, socket_path))
            .map(PathBuf::from);
        targets.push(ReapTarget {
            pid,
            start_id,
            worker_socket,
            kind: ReapKind::Worker,
        });
    }
    targets
}

#[cfg(target_os = "linux")]
fn socket_spelling_of(pid: u32, value: &str) -> String {
    let path = Path::new(value);
    if path.is_absolute() {
        return normalize_socket_spelling(path);
    }
    match std::fs::read_link(format!("/proc/{pid}/cwd")) {
        Ok(cwd) => normalize_socket_spelling(&cwd.join(path)),
        Err(_) => String::new(),
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_product_binary(exe: &str) -> bool {
    matches!(
        Path::new(exe).file_name().and_then(|name| name.to_str()),
        Some("prime-agent" | "pa-daemon")
    )
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_worker_argv(argv: &[String]) -> bool {
    argv.first().is_some_and(|exe| is_product_binary(exe))
        && argv.get(1).map(String::as_str) == Some("worker")
}

#[cfg(target_os = "linux")]
pub(crate) fn is_our_worker_socket(path: &str, supervisor_socket: &Path) -> bool {
    let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let key = crate::paths::hash_key(&supervisor_socket.to_string_lossy(), 12);
    normalize_socket_spelling(Path::new(path).parent().unwrap_or(Path::new(path)))
        == normalize_socket_spelling(&crate::platform::socket_dir())
        && name.starts_with(&format!("worker-{key}-"))
        && Path::new(name).extension().is_some_and(|ext| ext == "sock")
}

#[cfg(not(target_os = "linux"))]
fn same_socket_worker_targets(
    _socket_path: &Path,
    _protected: &HashSet<u32>,
    _active_session: Option<&str>,
) -> Vec<ReapTarget> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn proc_environ_names_active_session(pid: u32, active_session: &str) -> bool {
    read_proc_environ(pid).is_some_and(|environ| {
        environ.iter().any(|entry| {
            entry
                .strip_prefix(&format!("{}=", crate::worker::WORKER_ACTIVE_SESSION_ID_ENV))
                .is_some_and(|value| value == active_session)
        })
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
#[allow(dead_code)]
fn proc_environ_names_active_session(_pid: u32, _active_session: &str) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn same_socket_supervisor_targets(socket_path: &Path) -> Vec<ReapTarget> {
    let socket = normalize_socket_spelling(socket_path);
    let mut targets = Vec::new();
    for pid in numeric_proc_entries() {
        if pid == std::process::id() {
            continue;
        }
        let start_id = crate::lease::get_process_start_id(pid);
        let Some(mut argv) = read_proc_argv(pid) else {
            continue;
        };
        resolve_relative_socket_tokens(pid, &mut argv);
        if !supervisor_argv_names_socket(&argv, &socket) {
            continue;
        }
        if !exe_is_product_binary(pid) {
            continue;
        }
        if crate::lease::get_process_start_id(pid).as_deref() != start_id.as_deref() {
            continue;
        }
        targets.push(ReapTarget {
            pid,
            start_id,
            worker_socket: None,
            kind: ReapKind::Supervisor,
        });
    }
    targets
}

#[cfg(not(target_os = "linux"))]
fn same_socket_supervisor_targets(_socket_path: &Path) -> Vec<ReapTarget> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn resolve_relative_socket_tokens(pid: u32, argv: &mut [String]) {
    let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
        return;
    };
    for flag in ["--daemon-socket", "--socket"] {
        for index in 0..argv.len().saturating_sub(1) {
            if argv[index] == flag && !Path::new(&argv[index + 1]).is_absolute() {
                argv[index + 1] = cwd.join(&argv[index + 1]).to_string_lossy().to_string();
            }
        }
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn supervisor_argv_names_socket(argv: &[String], socket: &str) -> bool {
    let Some(exe) = argv.first() else {
        return false;
    };
    if !is_product_binary(exe) {
        return false;
    }
    let after_flag = |flag: &str| {
        argv.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
    };
    let names_socket = |named: &str| {
        if Path::new(named).is_absolute() {
            normalize_socket_spelling(Path::new(named)) == socket
        } else {
            false
        }
    };
    match after_flag("--daemon-socket") {
        Some(named) => names_socket(named) && argv.iter().any(|arg| arg == "daemon"),
        None => {
            after_flag("--socket").is_some_and(names_socket)
                && argv.iter().any(|arg| arg == "supervisor")
        }
    }
}

#[cfg(unix)]
fn is_unix_socket_file(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_unix_socket_file(_path: &Path) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn protected_worker_pids(agent_dir: &Path, socket_path: &Path) -> HashSet<u32> {
    let ours = normalize_socket_spelling(socket_path);
    let mut protected = HashSet::new();
    let Ok(spellings) = std::fs::read_dir(agent_dir.join("daemon-workers")) else {
        return protected;
    };
    for spelling in spellings.flatten() {
        let dir = spelling.path();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(descriptor) =
                serde_json::from_str::<crate::descriptor::WorkerDescriptor>(&content)
            else {
                continue;
            };
            if descriptor.version != 2 || descriptor.pid == 0 {
                continue;
            }
            let spelling =
                match socket_spelling_of(descriptor.pid as u32, &descriptor.supervisor_socket_path)
                {
                    spelling if spelling.is_empty() => continue,
                    spelling => spelling,
                };
            if spelling != ours {
                continue;
            }
            if descriptor.stop_requested_at.is_some() {
                continue;
            }
            let identity_holds = match &descriptor.process_start_id {
                Some(expected) => crate::lease::get_process_start_id(descriptor.pid as u32)
                    .is_none_or(|observed| observed == expected.as_str()),
                None => true,
            };
            if identity_holds {
                protected.insert(descriptor.pid as u32);
            }
        }
    }
    protected
}

#[cfg(not(target_os = "linux"))]
fn protected_worker_pids(agent_dir: &Path, socket_path: &Path) -> HashSet<u32> {
    let _ = (agent_dir, socket_path);
    HashSet::new()
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn normalize_socket_spelling(path: &Path) -> String {
    if let Ok(canonical) = path.canonicalize() {
        return canonical.to_string_lossy().to_string();
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.to_string_lossy().to_string()
}

#[cfg(target_os = "linux")]
fn numeric_proc_entries() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_string_lossy().parse::<u32>().ok())
        .collect()
}

#[cfg(target_os = "linux")]
fn read_proc_environ(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        bytes
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| String::from_utf8_lossy(entry).to_string())
            .collect(),
    )
}

#[cfg(target_os = "linux")]
fn exe_is_product_binary(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
        let name = exe.to_string_lossy();
        let name = name.trim_end_matches(" (deleted)");
        is_product_binary(name)
    })
}

#[cfg(target_os = "linux")]
fn read_proc_argv(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        bytes
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| String::from_utf8_lossy(entry).to_string())
            .collect(),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn target(pid: u32) -> ReapTarget {
        ReapTarget {
            pid,
            start_id: crate::lease::get_process_start_id(pid),
            worker_socket: None,
            kind: ReapKind::Worker,
        }
    }

    struct ReapOnDrop(Option<std::process::Child>);

    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_abandoned_id_filter_matches_the_stamped_env_only() {
        let unstamped_guard = ReapOnDrop(
            std::process::Command::new("sleep")
                .arg("300")
                .env_remove(crate::worker::WORKER_ACTIVE_SESSION_ID_ENV)
                .spawn()
                .expect("spawn unstamped sleep")
                .into(),
        );
        assert!(
            !proc_environ_names_active_session(
                unstamped_guard
                    .0
                    .as_ref()
                    .expect("guard holds the child")
                    .id(),
                "6b558be357e3"
            ),
            "an unstamped environment never matches the abandoned id"
        );
        let stamped_guard = ReapOnDrop(
            std::process::Command::new("sleep")
                .arg("300")
                .env(crate::worker::WORKER_ACTIVE_SESSION_ID_ENV, "6b558be357e3")
                .spawn()
                .expect("spawn stamped sleep")
                .into(),
        );
        let stamped = stamped_guard
            .0
            .as_ref()
            .expect("guard holds the child")
            .id();
        let stamped_matches = {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if proc_environ_names_active_session(stamped, "6b558be357e3") {
                    break true;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the stamped environment never matched its abandoned id"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        assert!(
            stamped_matches,
            "the stamped environment matches its abandoned id"
        );
        assert!(
            !proc_environ_names_active_session(stamped, "other-id"),
            "a different abandoned id never matches"
        );
        assert!(
            !proc_environ_names_active_session(0, "6b558be357e3"),
            "an unreadable pid is the conservative no-match"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_real_process_stops_inside_the_term_grace() {
        let mut child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        assert!(
            pa_core::platform::process::open_pidfd(pid).is_ok(),
            "the kernel-held handle opens"
        );
        let outcome = stop_target(&target(pid)).await;
        let _ = child.wait();
        assert_eq!(outcome, ReapOutcome::Term, "sleep must exit on SIGTERM");
    }

    #[tokio::test]
    async fn a_term_ignoring_process_dies_to_the_stop_escalation() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let trap_armed = dir.path().join("trap-armed");
        let term_delivered = dir.path().join("term-delivered");
        let child = std::process::Command::new("bash")
            .arg("-c")
            .arg("trap ': > \"$2\"' TERM; : > \"$1\"; while :; do :; done")
            .arg("bash")
            .arg(&trap_armed)
            .arg(&term_delivered)
            .spawn()
            .expect("spawn term-ignoring bash");
        let mut guard = ReapOnDrop(Some(child));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !trap_armed.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(trap_armed.exists(), "the trap never armed");
        let pid = guard.0.as_ref().expect("guard holds the child").id();
        let outcome = stop_process(pid, crate::lease::get_process_start_id(pid)).await;
        assert_eq!(
            outcome,
            ReapOutcome::Kill,
            "the stop escalation must SIGKILL a term-ignoring worker"
        );
        assert!(
            term_delivered.exists(),
            "the escalation must deliver its TERM before the KILL"
        );
        let mut child = guard.0.take().expect("guard holds the child");
        let status = child.wait().expect("reap the escalated child");
        assert_eq!(
            pa_core::platform::process::termination_signal(&status),
            Some(9),
            "the child's death must be the escalation's SIGKILL"
        );
    }

    #[tokio::test]
    async fn a_vanished_pid_reports_already_gone() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        let _ = child.wait();
        assert_eq!(stop_target(&target(pid)).await, ReapOutcome::AlreadyGone);
    }

    #[tokio::test]
    async fn a_recycled_pid_is_never_signaled() {
        let mut child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let mut stale = target(pid);
        stale.start_id = stale.start_id.map(|id| id + "recycled");
        assert_eq!(stop_target(&stale).await, ReapOutcome::AlreadyGone);
        assert!(
            child.try_wait().expect("child alive").is_none(),
            "the recycled identity must not have been signaled"
        );
        let mut unobservable = target(pid);
        unobservable.start_id = None;
        assert_eq!(
            stop_target(&unobservable).await,
            ReapOutcome::AlreadyGone,
            "an unverifiable identity is never signaled"
        );
        assert!(
            child.try_wait().expect("child alive").is_none(),
            "the unverifiable identity must not have been signaled"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn worker_argv_shapes() {
        let worker = ["/bin/prime-agent", "worker"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let pa_daemon_worker = ["/usr/bin/pa-daemon", "worker", "--flag"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let kernel = [
            "/opt/kernel-venv/bin/python",
            "-m",
            "prime_agent_runtime.kernel",
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let bash_child = ["/usr/bin/sleep", "300"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let bare = ["/usr/local/bin/prime-agent"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let worker_flag_second = ["/usr/local/bin/prime-agent", "--mode", "worker"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(is_worker_argv(&worker), "the product worker role");
        assert!(
            is_worker_argv(&pa_daemon_worker),
            "the pa-daemon worker role"
        );
        assert!(!is_worker_argv(&kernel), "a session kernel never matches");
        assert!(
            !is_worker_argv(&bash_child),
            "an inherited-env bash child never matches"
        );
        assert!(
            !is_worker_argv(&bare),
            "a bare product binary never matches"
        );
        assert!(
            !is_worker_argv(&worker_flag_second),
            "a flag never substitutes for the role argument"
        );
        let foreign_worker_arg = ["/usr/bin/python", "worker"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(
            !is_worker_argv(&foreign_worker_arg),
            "a foreign binary with a worker argument never matches"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_exe_gate_reads_the_kernel_binary() {
        let mut child = std::process::Command::new("sleep")
            .arg("2")
            .spawn()
            .expect("spawn sleep");
        assert!(
            !exe_is_product_binary(child.id()),
            "a foreign executable never passes the unforgeable gate"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn the_exe_gate_accepts_replaced_binaries() {
        let replaced = "/opt/prime-agent/bin/prime-agent (deleted)";
        assert!(
            is_product_binary(replaced.trim_end_matches(" (deleted)")),
            "the deleted-suffix spelling still identifies the product binary"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_supervisor_match_normalizes_both_spellings() {
        let direct = [
            "/usr/bin/prime-agent",
            "--mode",
            "daemon",
            "--daemon-socket",
            "/tmp/x/daemon.sock",
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        assert!(supervisor_argv_names_socket(
            &direct,
            &normalize_socket_spelling(Path::new("/tmp/x/daemon.sock"))
        ));
        let dotted = [
            "/usr/bin/prime-agent",
            "--mode",
            "daemon",
            "--daemon-socket",
            "/tmp/x/y/../daemon.sock",
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        assert!(
            supervisor_argv_names_socket(
                &dotted,
                &normalize_socket_spelling(Path::new("/tmp/x/daemon.sock"))
            ),
            "the .. spelling of the same socket still matches"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn our_worker_socket_names_only() {
        let supervisor = Path::new("/tmp/prime-agent-1000/daemon.sock");
        let key = crate::paths::hash_key(&supervisor.to_string_lossy(), 12);
        let dir = crate::platform::socket_dir().to_string_lossy().to_string();
        let ours = format!("{dir}/worker-{key}-abcdef123456.sock");
        assert!(
            is_our_worker_socket(&ours, supervisor),
            "the deterministic name matches"
        );
        assert!(
            !is_our_worker_socket(&format!("{dir}/worker-OTHERKEY00-abcdef.sock"), supervisor),
            "another socket's key never matches"
        );
        assert!(
            !is_our_worker_socket("/etc/passwd", supervisor),
            "an arbitrary path never matches"
        );
        assert!(
            !is_our_worker_socket(
                &format!("/tmp/elsewhere/worker-{key}-abcdef123456.sock"),
                supervisor
            ),
            "a matching name outside the socket dir never matches"
        );
    }

    #[test]
    fn supervisor_argv_shapes() {
        let product = [
            "/usr/local/bin/prime-agent",
            "--mode",
            "daemon",
            "--daemon-socket",
            "/tmp/sock/daemon.sock",
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let direct = [
            "/usr/bin/pa-daemon",
            "supervisor",
            "--socket",
            "/tmp/sock/daemon.sock",
            "--agent-dir",
            "/agent",
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let other_socket = [
            "/usr/local/bin/prime-agent",
            "--mode",
            "daemon",
            "--daemon-socket",
            "/tmp/OTHER/daemon.sock",
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let interactive = ["/usr/local/bin/prime-agent"]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(supervisor_argv_names_socket(
            &product,
            "/tmp/sock/daemon.sock"
        ));
        assert!(supervisor_argv_names_socket(
            &direct,
            "/tmp/sock/daemon.sock"
        ));
        assert!(!supervisor_argv_names_socket(
            &other_socket,
            "/tmp/sock/daemon.sock"
        ));
        assert!(!supervisor_argv_names_socket(
            &interactive,
            "/tmp/sock/daemon.sock"
        ));
    }
}
