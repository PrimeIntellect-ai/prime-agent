#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![cfg(unix)]

use std::io::{BufRead, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::fcntl::{fcntl, FcntlArg::F_SETFL, OFlag};
use nix::pty::{openpty, Winsize};
use serde_json::{json, Value};

use pa_tui::interactive::{
    run_interactive, InteractiveOptions, ModelSelection, SessionSelection, UiMode,
};

const KITTY_QUERY: &[u8] = b"\x1b[?u";
const KITTY_ANSWER: &[u8] = b"\x1b[?7u\x1b[?62;c";
const ALT_SCREEN_LEAVE: &[u8] = b"\x1b[?1049l";
const TAIL_MARK: &[u8] = b"\x1b[?2026l\x1b[0m";
#[allow(dead_code)]
const STALL_MSG: &[u8] = b"shutdown stalled; forced exit.";
const FIRST_ROW: &[u8] = b"row 0";
const CHILD_SOCKET_ENV: &str = "PA_SLOW_DRAIN_CHILD_SOCKET";
const READ_RATE_BYTES_PER_S: f64 = 96.0 * 1024.0;
const SEED_MESSAGES: usize = 1_600;
const LAST_ROW: &[u8] = b"row 1599";
const EXIT_HINT_ROW: &[u8] = b"Press Ctrl+C again to exit";

#[test]
fn slow_drain_child_mode() {
    let Ok(socket) = std::env::var(CHILD_SOCKET_ENV) else {
        return;
    };
    let options = child_options(PathBuf::from(socket));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async move {
        let outcome = run_interactive(options.clone(), UiMode::Terminal)
            .await
            .expect("the chat surface ran");
        if let Some(hint) = outcome.resume_hint {
            println!("\x1b[2m{hint}\x1b[22m");
        }
        pa_tui::exit_guard::note_exit_progress();
        std::thread::sleep(Duration::from_millis(300));
    });
}

static HARNESS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_slow_drain_flushes_the_whole_transcript_without_forcing_the_exit() {
    let _lock = match HARNESS_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut harness = SlowDrainHarness::start();

    harness.wait_from_start(KITTY_QUERY, "the kitty capability query");
    harness.write(KITTY_ANSWER);
    harness.wait_from_start(LAST_ROW, "the attach snapshot rendered");
    harness.settle();

    let mark = harness.mark();
    harness.write(b"\x03");
    std::thread::sleep(Duration::from_millis(400));
    let keys_sent = Instant::now();
    harness.write(b"\x03");

    let drained = harness.pump_until_exit(READ_RATE_BYTES_PER_S, Duration::from_secs(120));
    let exit_wall = keys_sent.elapsed();
    assert_eq!(
        harness.wait_child_exit(Duration::from_secs(5)),
        Some(0),
        "the child exits cleanly through its own exit path"
    );
    harness.settle();
    let output = harness.output();
    let _ = mark;

    assert!(
        exit_wall >= Duration::from_millis(1_800),
        "the paced drain must outlast the 1500ms deadline (wall {exit_wall:?}, {}KiB drained)",
        drained / 1024
    );
    assert!(
        find_subsequence(&output, STALL_MSG).is_none(),
        "a draining terminal must never read as a stalled shutdown"
    );
    let first_row_at = find_subsequence_last(&output, FIRST_ROW)
        .expect("the flush wrote the transcript's first row");
    let last_user_row = format!("row {}", SEED_MESSAGES - 2).into_bytes();
    let last_row_at = find_subsequence_last(&output, &last_user_row)
        .expect("the flush wrote the transcript's last user row");
    let dock_at =
        find_subsequence_last(&output, EXIT_HINT_ROW).expect("the flush wrote the dock rows");
    let leave_at =
        find_subsequence(&output, ALT_SCREEN_LEAVE).expect("the exit left the alternate screen");
    assert!(
        leave_at < first_row_at && first_row_at < last_row_at && last_row_at < dock_at,
        "the flushed rows follow the alt-screen leave (output {}B, leave_at {leave_at}, first_row_at {first_row_at}, last_row_at {last_row_at}, dock_at {dock_at})",
        output.len()
    );
    let tail_at = find_subsequence_last(&output, TAIL_MARK)
        .expect("the release tail wrote its restore sequence");
    assert!(
        tail_at > last_row_at,
        "the terminal restore must follow the last flushed row"
    );
}

#[test]
fn a_stalled_drain_still_fires_the_force_quit() {
    let _lock = match HARNESS_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut harness = SlowDrainHarness::start();

    harness.wait_from_start(KITTY_QUERY, "the kitty capability query");
    harness.write(KITTY_ANSWER);
    harness.wait_from_start(LAST_ROW, "the attach snapshot rendered");
    harness.settle();

    harness.write(b"\x03");
    std::thread::sleep(Duration::from_millis(400));
    let keys_sent = Instant::now();
    harness.write(b"\x03");

    std::thread::sleep(Duration::from_millis(2_500));
    assert!(
        harness.child_alive(),
        "the force-quit's restore writes block on the full pty until the drain resumes"
    );

    let _ = harness.pump_until_exit(READ_RATE_BYTES_PER_S, Duration::from_secs(60));
    let exit_wall = keys_sent.elapsed();
    assert_eq!(
        harness.wait_child_exit(Duration::from_secs(5)),
        Some(0),
        "the forced exit ends the process with the guard's exit code"
    );
    harness.settle();
    let output2 = harness.output();
    let leave_count = output2
        .windows(ALT_SCREEN_LEAVE.len())
        .filter(|w| *w == ALT_SCREEN_LEAVE)
        .count();
    assert!(
        leave_count >= 2,
        "the forced restore ran after the exit path's own leave (leaves {leave_count}, wall {exit_wall:?})"
    );
    let last_user_row = format!("row {}", SEED_MESSAGES - 2).into_bytes();
    let last_user_copies = output2
        .windows(last_user_row.len())
        .filter(|w| *w == last_user_row.as_slice())
        .count();
    assert_eq!(
        last_user_copies, 1,
        "the stalled drain must not read as a healthy one: the flush is cut at the stall (wall {exit_wall:?})"
    );
    assert!(
        exit_wall < Duration::from_secs(8),
        "the forced exit lands inside the stall window plus the grace (wall {exit_wall:?})"
    );
}

#[test]
fn a_ctrl_c_that_closes_settings_never_arms_the_force_quit() {
    let _lock = match HARNESS_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut harness = SlowDrainHarness::start();

    harness.wait_from_start(KITTY_QUERY, "the kitty capability query");
    harness.write(KITTY_ANSWER);
    harness.wait_from_start(LAST_ROW, "the attach snapshot rendered");
    harness.settle();

    let mark = harness.mark();
    for key in b"/settings\r" {
        harness.write(&[*key]);
        harness.master.drain_until_quiet(1);
    }
    harness
        .master
        .wait_from(mark, b"Type to search", "the settings menu");
    harness.settle();

    let mark = harness.mark();
    harness.write(b"\x03");
    std::thread::sleep(Duration::from_millis(400));
    harness.write(b"\x03");
    harness
        .master
        .wait_from(mark, EXIT_HINT_ROW, "the exit hint");

    let until = Instant::now() + Duration::from_millis(2_500);
    while Instant::now() < until {
        harness.master.drain_until_quiet(1);
    }
    assert!(
        harness.child_alive(),
        "the watchdog force-quit a live loop that handled every Ctrl+C press"
    );
}

struct SlowDrainHarness {
    child: Child,
    _server: std::thread::JoinHandle<()>,
    master: PtyReader,
}

impl SlowDrainHarness {
    fn start() -> SlowDrainHarness {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let socket = dir.path().join("tui.sock");
        let supervisor = MockSupervisor::bind(&socket);
        let server = std::thread::spawn(move || supervisor.serve());

        let pty = openpty(
            Some(&Winsize {
                ws_row: 40,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .expect("open pty");

        let child = spawn_child(&socket, &pty.slave);
        std::mem::forget(dir);
        SlowDrainHarness {
            child,
            _server: server,
            master: PtyReader::new(pty.master),
        }
    }

    fn mark(&self) -> usize {
        self.master.mark()
    }

    fn write(&mut self, payload: &[u8]) {
        self.master.write(payload);
    }

    fn wait_from_start(&mut self, needle: &[u8], what: &str) {
        self.master.wait_from(0, needle, what);
    }

    fn settle(&mut self) {
        self.master.drain_until_quiet(20);
    }

    fn output(&self) -> Vec<u8> {
        self.master.output.clone()
    }

    fn child_alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    fn wait_child_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().ok().flatten() {
                return status.code();
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn pump_until_exit(&mut self, rate: f64, deadline: Duration) -> usize {
        let deadline = Instant::now() + deadline;
        let slice = Duration::from_millis(4);
        let slice_bytes = (rate * slice.as_secs_f64()).max(1.0) as usize;
        let mut drained = 0usize;
        loop {
            if self.child.try_wait().ok().flatten().is_some() {
                return drained;
            }
            if Instant::now() > deadline {
                return drained;
            }
            let mut buffer = [0u8; 4096];
            let want = buffer.len().min(slice_bytes.max(1));
            match self.master.file.read(&mut buffer[..want]) {
                Ok(0) | Err(_) => std::thread::sleep(slice),
                Ok(n) => {
                    self.master.output.extend_from_slice(&buffer[..n]);
                    drained += n;
                }
            }
            std::thread::sleep(slice);
        }
    }
}

impl Drop for SlowDrainHarness {
    fn drop(&mut self) {
        // A panicking wait must never leak the pty child (it owns its
        // session's controlling terminal).
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct PtyReader {
    file: std::fs::File,
    output: Vec<u8>,
}

impl PtyReader {
    fn new(master: OwnedFd) -> PtyReader {
        let fd = master.as_raw_fd();
        fcntl(fd, F_SETFL(OFlag::O_NONBLOCK)).expect("pty master non-blocking");
        PtyReader {
            file: master.into(),
            output: Vec::new(),
        }
    }

    fn mark(&self) -> usize {
        self.output.len()
    }

    fn write(&mut self, payload: &[u8]) {
        self.file.write_all(payload).expect("write to the pty");
    }

    fn drain_until_quiet(&mut self, quiet_polls: usize) {
        let mut quiet = 0;
        while quiet < quiet_polls {
            let mut buffer = [0u8; 8192];
            match self.file.read(&mut buffer) {
                Ok(0) | Err(_) => quiet += 1,
                Ok(n) => {
                    self.output.extend_from_slice(&buffer[..n]);
                    quiet = 0;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_from(&mut self, mark: usize, needle: &[u8], what: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if find_subsequence(&self.output[mark..], needle).is_some() {
                return;
            }
            let mut buffer = [0u8; 8192];
            match self.file.read(&mut buffer) {
                Ok(0) | Err(_) => {}
                Ok(n) => self.output.extend_from_slice(&buffer[..n]),
            }
            if Instant::now() > deadline {
                let text = String::from_utf8_lossy(&self.output[mark..]);
                panic!(
                    "timeout waiting for {what} (needle {needle:?}); pty tail since mark:\n{text}"
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_subsequence_last(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rev()
        .position(|window| window == needle)
        .map(|at| haystack.len() - at - needle.len())
}

fn spawn_child(socket: &Path, slave: &OwnedFd) -> Child {
    fn claim_controlling_tty(fd: i32) -> std::io::Result<()> {
        nix::unistd::setsid()?;
        // TIOCSCTTY is already the request type on Linux and a `u32` on macOS.
        #[allow(clippy::cast_lossless)]
        let rc = unsafe { libc::ioctl(fd, libc::TIOCSCTTY as libc::c_ulong, 0) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    let slave_fd = slave.as_raw_fd();
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .arg("--exact")
        .arg("slow_drain_child_mode")
        .env(CHILD_SOCKET_ENV, socket)
        .env_remove("TMUX")
        .stdin(slave_as_stdio(slave))
        .stdout(slave_as_stdio(slave))
        .stderr(slave_as_stdio(slave));
    // SAFETY: the pre_exec hook is the supported std seam for
    // session/terminal setup; it runs post-fork pre-exec in the child only and cannot allocate.
    unsafe {
        command.pre_exec(move || claim_controlling_tty(slave_fd));
    }
    command.spawn().expect("spawn pty child")
}

fn slave_as_stdio(slave: &OwnedFd) -> Stdio {
    slave.try_clone().expect("clone pty slave").into()
}

fn child_options(socket: PathBuf) -> InteractiveOptions {
    InteractiveOptions {
        socket_path: socket,
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        script_path: None,
        model_selection: ModelSelection::default(),
        model_catalog: Vec::new(),
        model_configured_providers: std::collections::HashSet::default(),
        model_recent_models: Vec::new(),
        default_thinking_level: None,
        no_session: false,
        session: SessionSelection::New,
        initial_message: None,
        show_images: true,
        fullscreen_mouse: true,
        theme: "prime".to_string(),
        code_block_indent: "  ".to_string(),
        tree_filter_mode: String::new(),
        branch_summary_skip_prompt: false,
        version: "0.0.0".to_string(),
        onboarding: None,
        telemetry_disabled: None,
        client_auth: None,
        traces: None,
        provider_auth: None,
        update_commands: None,
        telemetry: None,
        keybindings: pa_tui::keybindings::KeybindingsManager::new(),
        session_rlm_depth: None,
        prompt_stash: std::sync::Arc::default(),
        session_has_children: false,
        restore_dock_focus: false,
        client_settings: None,
    }
}

struct MockSupervisor {
    listener: std::os::unix::net::UnixListener,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path) -> Self {
        MockSupervisor {
            listener: std::os::unix::net::UnixListener::bind(socket).expect("bind mock socket"),
        }
    }

    fn serve(self) {
        for stream in self.listener.incoming() {
            match stream {
                Ok(stream) => Self::serve_connection(stream),
                Err(_) => return,
            }
        }
    }

    fn serve_connection(stream: std::os::unix::net::UnixStream) {
        let write_stream = stream.try_clone().expect("clone mock socket");
        let mut writer = write_stream;
        let mut reader = std::io::BufReader::new(stream);
        write_json(
            &mut writer,
            &json!({
                "type": "daemon_hello",
                "protocol": { "name": "prime-agent.daemon", "version": 7 },
                "serverCapabilities": [],
                "clientId": "mock",
            }),
        );
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(envelope) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            let id = envelope.get("id").and_then(Value::as_str).unwrap_or("");
            let command = envelope.get("command").cloned().unwrap_or(Value::Null);
            let command_type = command
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            match command_type.as_str() {
                "create" => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "create",
                            "success": true,
                            "data": {
                                "activeSessionId": "s1",
                                "id": "s1",
                                "sessionId": "sess-1",
                                "sessionFile": "/tmp/sess-1.jsonl",
                            },
                        }),
                    );
                }
                "attach" => {
                    write_json(&mut writer, &attach_data(id));
                }
                _ => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": command_type,
                            "success": true,
                            "data": {},
                        }),
                    );
                }
            }
        }
    }
}

fn write_json(writer: &mut std::os::unix::net::UnixStream, value: &Value) {
    let mut line = serde_json::to_string(value).expect("serialize mock frame");
    line.push('\n');
    writer.write_all(line.as_bytes()).expect("write mock frame");
    writer.flush().expect("flush mock frame");
}

fn attach_data(id: &str) -> Value {
    let messages: Vec<Value> = (0..SEED_MESSAGES)
        .map(|index| {
            json!({
                "role": if index % 2 == 0 { "user" } else { "assistant" },
                "content": [{
                    "type": "text",
                    "text": format!(
                        "row {index} the slow-drain exit guard harness wraps this text at the terminal width so each seeded message renders as several flushed rows"
                    ),
                }],
            })
        })
        .collect();
    json!({
        "type": "response",
        "id": id,
        "command": "attach",
        "success": true,
        "data": {
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "activeSessionId": "s1",
            "snapshot": {
                "activeSessionId": "s1",
                "summary": { "id": "s1", "cwd": "/tmp" },
                "state": {
                    "activeSessionId": "s1",
                    "cwd": "/tmp",
                    "sessionId": "sess-1",
                    "sessionName": "slow drain exit guard e2e",
                    "model": null,
                    "isStreaming": false,
                    "isCompacting": false,
                    "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
                },
                "messages": messages,
                "lastEventSequence": 0,
            },
            "replay": null,
        },
    })
}
