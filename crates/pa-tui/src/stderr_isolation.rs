use std::io;
#[cfg(unix)]
use std::io::IsTerminal;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, Once};
#[cfg(unix)]
use std::thread::ThreadId;

#[cfg(unix)]
enum Owner {
    Thread(ThreadId),
    TokioTask(tokio::task::Id),
}

#[cfg(unix)]
impl PartialEq for Owner {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Thread(left), Self::Thread(right)) => left == right,
            (Self::TokioTask(left), Self::TokioTask(right)) => left == right,
            _ => false,
        }
    }
}

#[cfg(unix)]
struct Mounted {
    owner: Owner,
    guard: pa_types::platform::terminal::StderrIsolation,
}

#[cfg(unix)]
static MOUNTED: Mutex<Option<Mounted>> = Mutex::new(None);
#[cfg(unix)]
static PANIC_HOOK: Once = Once::new();

#[cfg(unix)]
fn current_owner() -> Owner {
    tokio::task::try_id().map_or_else(
        || Owner::Thread(std::thread::current().id()),
        Owner::TokioTask,
    )
}

#[cfg(unix)]
fn mounted() -> MutexGuard<'static, Option<Mounted>> {
    MOUNTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
fn ensure_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if release_for_owner_panic() {
                pa_types::platform::terminal::restart_output();
                let mut out = std::io::stdout();
                let _ = std::io::Write::write_all(&mut out, b"\x1b[?2026l\x1b[0m");
                crate::altscreen::force_leave(&mut out);
                let _ = crossterm::terminal::disable_raw_mode();
            }
            previous(info);
        }));
    });
}

#[cfg(unix)]
fn release_for_owner_panic() -> bool {
    let owner = current_owner();
    let mut state = mounted();
    let Some(mounted) = state.as_mut() else {
        return false;
    };
    if mounted.owner != owner {
        return false;
    }
    if mounted.guard.release().is_ok() {
        *state = None;
    }
    true
}

#[cfg(unix)]
pub(crate) fn mount() -> io::Result<()> {
    let owner = current_owner();
    let mut state = mounted();
    if let Some(mounted) = state.as_mut() {
        mounted.owner = owner;
        return Ok(());
    }
    drop(state);

    if !std::io::stderr().is_terminal() {
        return Ok(());
    }
    ensure_panic_hook();

    let mut state = mounted();
    if let Some(mounted) = state.as_mut() {
        mounted.owner = owner;
    } else {
        *state = Some(Mounted {
            owner,
            guard: pa_types::platform::terminal::StderrIsolation::acquire()?,
        });
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn release() -> io::Result<()> {
    let mut state = mounted();
    let Some(mounted) = state.as_mut() else {
        return Ok(());
    };
    mounted.guard.release()?;
    *state = None;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    const CHILD_ENV: &str = "PA_TUI_STDERR_ISOLATION_CHILD";
    const TEST_PATH: &str = "stderr_isolation::tests::owner_panic_restores_before_reporting_without_reader_registry_deadlock";

    fn write_stderr(text: &[u8]) {
        std::io::stderr()
            .lock()
            .write_all(text)
            .expect("write stderr probe");
    }

    fn slave_stdio(slave: &OwnedFd) -> Stdio {
        slave.try_clone().expect("clone pty slave").into()
    }

    #[test]
    fn owner_panic_restores_before_reporting_without_reader_registry_deadlock() {
        if std::env::var_os(CHILD_ENV).is_some() {
            write_stderr(b"before|");
            crate::altscreen::enter().expect("enter alternate screen");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let task = tokio::spawn(async {
                    let mut out = std::io::stdout();
                    crate::altscreen::enter_queued(&mut out).expect("adopt mounted screen");
                    write_stderr(b"hidden-owner|");
                    let panic = std::panic::catch_unwind(|| {
                        crate::input::with_reader_registry_locked_for_test(|| {
                            panic!("owner panic marker")
                        });
                    });
                    assert!(panic.is_err());
                    crate::input::request_reader_stop();
                });
                task.await.expect("owner task completes");
            });
            write_stderr(b"after-owner|");

            crate::altscreen::enter().expect("mount main-thread owner");
            runtime.block_on(async {
                let task = tokio::spawn(async { panic!("background panic marker") });
                assert!(task.await.is_err());
            });
            write_stderr(b"hidden-background|");
            crate::altscreen::leave().expect("leave alternate screen");
            write_stderr(b"after-background|");
            return;
        }

        let pty = nix::pty::openpty(None, None).expect("open panic cleanup pty");
        let mut master = std::fs::File::from(pty.master);
        let (output_tx, output_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                match master.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => output.extend_from_slice(&chunk[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = output_tx.send(output);
        });
        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", TEST_PATH, "--nocapture"])
            .env(CHILD_ENV, "1")
            .stdin(slave_stdio(&pty.slave))
            .stdout(slave_stdio(&pty.slave))
            .stderr(slave_stdio(&pty.slave))
            .spawn()
            .expect("spawn panic cleanup child");
        drop(pty.slave);
        let Ok(output) = output_rx.recv_timeout(std::time::Duration::from_secs(3)) else {
            let _ = child.kill();
            let _ = output_rx.recv_timeout(std::time::Duration::from_secs(3));
            let _ = child.wait();
            let _ = reader.join();
            panic!("panic cleanup deadlocked");
        };
        reader.join().expect("PTY reader finishes");
        let status = child.wait().expect("wait for panic cleanup child");
        assert!(status.success(), "isolated child failed: {status}");
        let output = String::from_utf8_lossy(&output);
        let before = output.find("before|").expect("pre-mount stderr is visible");
        let enter = output
            .find("\u{1b}[?1049h")
            .expect("alternate screen is entered before the panic");
        let leave = output
            .find("\u{1b}[?1049l")
            .expect("alternate screen is left before the panic report");
        let panic = output
            .find("owner panic marker")
            .expect("owner panic is reported after restore");
        let after = output
            .find("after-owner|")
            .expect("post-panic stderr is visible");
        assert!(before < enter && enter < leave && leave < panic && panic < after);
        assert!(output.contains("after-background|"));
        assert!(!output.contains("hidden-owner|"));
        assert!(!output.contains("background panic marker"));
        assert!(!output.contains("hidden-background|"));
    }
}

#[cfg(not(unix))]
pub(crate) fn mount() -> io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn release() -> io::Result<()> {
    Ok(())
}
