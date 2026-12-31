use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;

use super::super::pty::PtyChild;
use super::scenarios::{launch_scenario, spawn_for_scenario};
use super::{Mark, Measured, RunCtx, Scenario};

/// The ready needle: the tray's session-usage pill ("model · tokens
/// (percent)") — the first content the chat surface can only paint once
/// the daemon session is attached. A fresh session's usage is always
/// "0 (0%)".
const READY_NEEDLE: &str = "0 (0%)";

/// The child environment: hermetic (a clean env plus the isolation vars).
fn child_env(ctx: &RunCtx) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "PRIME_AGENT_CODING_AGENT_DIR".to_string(),
            ctx.agent_dir.display().to_string(),
        ),
        ("DO_NOT_TRACK".to_string(), "1".to_string()),
        ("TERM".to_string(), "xterm-ghostty".to_string()),
        ("TERM_PROGRAM".to_string(), "ghostty".to_string()),
    ];
    // PI_PACKAGE_DIR carries the packaged runtime dir to the binary and its
    // workers (a release binary resolves prime-agent-runtime/ beside the
    // executable or through it); PATH/HOME/TMPDIR are the ambient basics.
    for carry in ["PATH", "HOME", "TMPDIR", "PI_PACKAGE_DIR"] {
        if let Some(value) = std::env::var_os(carry) {
            env.push((carry.to_string(), value.to_string_lossy().to_string()));
        }
    }
    env
}
/// The ONE launch path: the pre-started daemon for warm-* scenarios, the
/// scenario's own resume target + first needle, the post-launch mechanics,
/// and the daemon teardown on every path. Both `run()` (single scenario)
/// and `run_suite()` call this.
pub(super) fn launch(
    ctx: &RunCtx,
    scenario: Scenario,
    run: usize,
) -> anyhow::Result<(Measured, Launch)> {
    let socket = run_socket(ctx, run);
    std::fs::create_dir_all(socket.parent().expect("a socket dir"))?;
    let mut daemon = if matches!(
        scenario,
        Scenario::WarmStart | Scenario::WarmReady | Scenario::AgentsViewWarm | Scenario::IdleCost
    ) {
        // AgentsViewWarm pre-starts so both TUIs share the daemon the first
        // populate warms; the single-scenario path cannot express that (its
        // second launch would spawn a second daemon), so it runs the first
        // populate only and the sample is the suite's warm number. IdleCost
        // pre-starts so the daemon is an owned pid whose /proc it can read.
        Some(start_daemon(ctx, &socket)?)
    } else {
        None
    };
    let daemon_pid = daemon.as_ref().map(|daemon| daemon.child.id() as i32);
    let outcome: anyhow::Result<(Measured, Launch)> = (|| {
        let mut launched = spawn_for_scenario(ctx, &socket, scenario, run)?;
        let sample = launch_scenario(ctx, &mut launched, scenario, daemon_pid)?;
        // The measured client must disconnect before daemon shutdown.
        // Keeping it alive while waiting for daemon exit can hold server
        // connection draining open or start the client's reconnect path.
        launched.child.finish();
        Ok((sample, launched))
    })();
    let stopped = stop_daemon(&socket);
    // Socket closure alone does not reap a daemon we directly spawned.
    // Keep ownership through shutdown, and fail before the guard's forced
    // cleanup if it does not exit normally.
    let exited = if let Some(daemon) = &mut daemon {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = daemon.child.try_wait()? {
                break if status.success() {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("the owned daemon exited with {status}"))
                };
            }
            if Instant::now() >= deadline {
                break Err(anyhow::anyhow!(
                    "the owned daemon did not exit after shutdown"
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    } else {
        Ok(())
    };
    let result = outcome?;
    stopped?;
    exited.with_context(|| format!("{scenario:?} run {run} daemon cleanup"))?;
    Ok(result)
}
/// One TUI child plus its teardown: Drop finishes the child, so every path —
/// success, `?` bubbles, panics — cleans up.
pub(super) struct Launch {
    pub(super) child: PtyChild,
    pub(super) socket: PathBuf,
    pub(super) first: Mark,
    pub(super) ready: Option<Mark>,
    spawned: Instant,
    liveness: Duration,
    /// Where the raw pty stream lands when the launch does NOT complete (the
    /// CI failure artifact for empty-tail debugging).
    stream_dump: Option<PathBuf>,
    pub(super) completed: bool,
}

impl Launch {
    /// Spawn the TUI (fresh daemon when none listens on `socket`), wait the
    /// first needle (the brand-splash paint, or the resumed transcript's
    /// marker), and record exec -> needle.
    pub(super) fn spawn(
        ctx: &RunCtx,
        socket: &Path,
        resume: Option<&Path>,
        first_needle: &[u8],
        stream_dump: PathBuf,
    ) -> anyhow::Result<Self> {
        let mut args = vec![
            "--daemon-socket".into(),
            socket.display().to_string().into(),
        ];
        if let Some(file) = resume {
            args.push("--resume".into());
            args.push(file.display().to_string().into());
        }
        let started = Instant::now();
        let child = PtyChild::spawn(
            &ctx.binary,
            &args,
            &child_env(ctx),
            &ctx.project_dir,
            120,
            36,
        )?;
        let what = if resume.is_some() {
            "the resumed transcript paint"
        } else {
            "the first paint"
        };
        let mut launch = Self {
            first: Mark {
                ms: 0.0,
                gap_ms: 0.0,
            },
            child,
            socket: socket.to_path_buf(),
            ready: None,
            spawned: started,
            liveness: ctx.liveness,
            stream_dump: Some(stream_dump),
            completed: false,
        };
        launch.child.wait_from(
            launch.child.mark(),
            first_needle,
            what,
            started + ctx.liveness,
        )?;
        launch.first = Mark::since(&launch.child, started);
        Ok(launch)
    }

    /// The ready metric: exec -> the tray's session-usage pill, the first
    /// attach-only content on the chat surface.
    pub(super) fn wait_ready(&mut self) -> anyhow::Result<()> {
        self.child.wait_screen_contains(
            READY_NEEDLE,
            "the attach pill",
            self.spawned + self.liveness,
        )?;
        self.ready = Some(Mark::since(&self.child, self.spawned));
        Ok(())
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(path) = &self.stream_dump {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, &self.child.output);
            }
        }
        self.child.finish();
    }
}
/// The per-run isolated socket path.
pub(super) fn run_socket(ctx: &RunCtx, run: usize) -> PathBuf {
    ctx.corpus_root
        .join("bench-runs")
        .join(format!("run-{run}"))
        .join("daemon.sock")
}

/// Start the daemon (own session, detached) and wait for the socket to
/// accept — the observable readiness.
fn start_daemon(ctx: &RunCtx, socket: &Path) -> anyhow::Result<DaemonChild> {
    std::fs::create_dir_all(socket.parent().expect("a socket dir"))?;
    let args: [std::ffi::OsString; 4] = [
        "--mode".into(),
        "daemon".into(),
        "--daemon-socket".into(),
        socket.display().to_string().into(),
    ];
    let env = child_env(ctx);
    let mut command = std::process::Command::new(&ctx.binary);
    command
        .args(&args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(&ctx.project_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    pa_core::platform::process::set_new_session(&mut command);
    DaemonChild {
        child: command.spawn()?,
    }
    .wait_until_ready(socket, Instant::now() + Duration::from_secs(30))
}

/// Direct child ownership survives startup and normal protocol shutdown.
/// Drop is an error-path fallback, restricted to this exact child handle.
pub(super) struct DaemonChild {
    pub(super) child: std::process::Child,
}

impl DaemonChild {
    pub(super) fn wait_until_ready(
        mut self,
        socket: &Path,
        deadline: Instant,
    ) -> anyhow::Result<Self> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!("the daemon exited before socket readiness: {status}");
            }
            if socket_accepts(socket) {
                return Ok(self);
            }
            if Instant::now() >= deadline {
                anyhow::bail!("the daemon socket never accepted: {}", socket.display());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        let _ = pa_core::platform::process::kill_pid(
            self.child.id() as i32,
            pa_core::platform::process::Signal::Kill,
        );
        let _ = self.child.wait();
    }
}

fn socket_accepts(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// Stop the daemon on `socket` by the shutdown protocol: the hello line,
/// the shutdown command, one response read, then wait until the socket no
/// longer accepts (the observable exit). A daemon that never stops fails
/// the run loudly — no pid sweeps.
fn stop_daemon(socket: &Path) -> anyhow::Result<()> {
    protocol_shutdown(socket);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !socket_accepts(socket) {
            let _ = std::fs::remove_file(socket);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!(
        "the daemon on {} kept accepting after the shutdown protocol; the run is not clean",
        socket.display()
    )
}

/// The daemon-shutdown protocol (the e2es' `graceful_shutdown` shape): the
/// hello line, the shutdown command, one response read.
pub(super) fn protocol_shutdown(socket: &Path) {
    let Ok(stream) = std::os::unix::net::UnixStream::connect(socket) else {
        return;
    };
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = write_half;
    // The hello can stall too: bound every read, not just the reply.
    if reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .is_err()
    {
        return;
    }
    let mut hello = String::new();
    if !matches!(reader.read_line(&mut hello), Ok(bytes) if bytes > 0) {
        return;
    }
    let command = serde_json::json!({
        "type": "command",
        "id": "bench-shutdown",
        "protocol": { "name": "prime-agent.daemon", "version": 7 },
        "command": { "type": "shutdown" },
    });
    let Ok(mut line) = serde_json::to_string(&command) else {
        return;
    };
    line.push('\n');
    if writer.write_all(line.as_bytes()).is_err() {
        return;
    }
    let _ = writer.flush();
    let _ = reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)));
    let mut response = String::new();
    let _ = reader.read_line(&mut response);
}
