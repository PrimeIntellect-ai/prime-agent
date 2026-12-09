use anyhow::Result;
use std::io::{IsTerminal, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

pub(crate) fn enable(out: &mut Stdout) -> Result<()> {
    if !ACTIVE.swap(true, Ordering::SeqCst) && out.is_terminal() {
        write_enable(out)?;
    }
    Ok(())
}

pub(crate) fn disable(out: &mut Stdout) -> Result<()> {
    if ACTIVE.swap(false, Ordering::SeqCst) && out.is_terminal() {
        write_disable(out)?;
    }
    Ok(())
}

fn write_enable(out: &mut Stdout) -> Result<()> {
    out.write_all(b"\x1b[?1002h\x1b[?1003h\x1b[?1006h")?;
    out.flush()?;
    Ok(())
}

fn write_disable(out: &mut Stdout) -> Result<()> {
    out.write_all(b"\x1b[?1006l\x1b[?1003l\x1b[?1002l")?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
pub(crate) static STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_roundtrips_without_a_terminal() {
        let _lock = match STATE_TEST_LOCK.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut out = std::io::stdout();
        let was_active = active();
        if was_active {
            disable(&mut out).expect("disable");
        }
        assert!(!active());
        enable(&mut out).expect("enable");
        assert!(active());
        disable(&mut out).expect("disable");
        assert!(!active());
        if was_active {
            enable(&mut out).expect("re-enable");
        }
    }
}
