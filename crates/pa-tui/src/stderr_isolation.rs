use std::io;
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
                crate::altscreen::force_leave(&mut std::io::stdout());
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
    ensure_panic_hook();
    let owner = current_owner();
    let mut state = mounted();
    match state.as_mut() {
        Some(mounted) => {
            mounted.owner = owner;
        }
        None => {
            *state = Some(Mounted {
                owner,
                guard: pa_types::platform::terminal::StderrIsolation::acquire()?,
            });
        }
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
    use super::{mount, release};
    use std::io::Write;
    use std::process::{Command, Stdio};

    const CHILD_ENV: &str = "PA_TUI_STDERR_ISOLATION_CHILD";
    const TEST_PATH: &str = "stderr_isolation::tests::owner_panic_restores_before_reporting_without_reader_registry_deadlock";

    fn write_stderr(text: &[u8]) {
        std::io::stderr()
            .lock()
            .write_all(text)
            .expect("write stderr probe");
    }

    #[test]
    fn owner_panic_restores_before_reporting_without_reader_registry_deadlock() {
        if std::env::var_os(CHILD_ENV).is_some() {
            write_stderr(b"before|");
            mount().expect("mount fd isolation");
            write_stderr(b"hidden-owner|");
            let panic = std::panic::catch_unwind(|| {
                crate::input::with_reader_registry_locked_for_test(|| panic!("owner panic marker"));
            });
            assert!(panic.is_err());
            crate::input::request_reader_stop();
            write_stderr(b"after-owner|");

            mount().expect("mount fd isolation again");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let task = tokio::spawn(async { panic!("background panic marker") });
                assert!(task.await.is_err());
            });
            write_stderr(b"hidden-background|");
            release().expect("release fd isolation");
            write_stderr(b"after-background|");
            return;
        }

        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", TEST_PATH, "--nocapture"])
            .env(CHILD_ENV, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn panic cleanup child");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while child
            .try_wait()
            .expect("poll panic cleanup child")
            .is_none()
        {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("panic cleanup deadlocked");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let output = child
            .wait_with_output()
            .expect("collect panic cleanup child");
        assert!(
            output.status.success(),
            "isolated child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let before = stderr.find("before|").expect("pre-mount stderr is visible");
        let panic = stderr
            .find("owner panic marker")
            .expect("owner panic is reported after restore");
        let after = stderr
            .find("after-owner|")
            .expect("post-panic stderr is visible");
        assert!(before < panic && panic < after);
        assert!(stderr.contains("after-background|"));
        assert!(!stderr.contains("hidden-owner|"));
        assert!(!stderr.contains("background panic marker"));
        assert!(!stderr.contains("hidden-background|"));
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
