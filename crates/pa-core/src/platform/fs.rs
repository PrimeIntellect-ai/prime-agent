//! Atomic file writes and explicit file/directory durability.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtomicWriteDurability {
    Unsynced,
    File,
    FileAndDirectory,
}

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtomicWriteSyncCalls {
    pub file: usize,
    pub directory: usize,
    pub settings_opt_in: usize,
}

#[cfg(test)]
thread_local! {
    static ATOMIC_WRITE_SYNC_CALLS: std::cell::Cell<AtomicWriteSyncCalls> =
        const { std::cell::Cell::new(AtomicWriteSyncCalls {
            file: 0,
            directory: 0,
            settings_opt_in: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn atomic_write_sync_calls() -> AtomicWriteSyncCalls {
    ATOMIC_WRITE_SYNC_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn record_file_sync(settings_opt_in: bool) {
    ATOMIC_WRITE_SYNC_CALLS.with(|calls| {
        let mut current = calls.get();
        current.file += 1;
        if settings_opt_in {
            current.settings_opt_in += 1;
        }
        calls.set(current);
    });
}

#[cfg(test)]
fn record_directory_sync() {
    ATOMIC_WRITE_SYNC_CALLS.with(|calls| {
        let mut current = calls.get();
        current.directory += 1;
        calls.set(current);
    });
}

pub(crate) fn atomic_write(
    path: &Path,
    content: &str,
    durability: AtomicWriteDurability,
) -> io::Result<()> {
    let temp = PathBuf::from(format!("{}.tmp{}", path.display(), std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        file.write_all(content.as_bytes())?;
        match durability {
            AtomicWriteDurability::Unsynced => {}
            AtomicWriteDurability::File | AtomicWriteDurability::FileAndDirectory => {
                file.sync_all()?;
                #[cfg(test)]
                record_file_sync(durability == AtomicWriteDurability::FileAndDirectory);
            }
        }
    }
    crate::platform::rename_onto(&temp, path)?;
    match durability {
        AtomicWriteDurability::Unsynced | AtomicWriteDurability::File => {}
        AtomicWriteDurability::FileAndDirectory => {
            sync_directory(path.parent().unwrap_or_else(|| Path::new(".")))?;
            #[cfg(test)]
            record_directory_sync();
        }
    }
    Ok(())
}

/// Sync an existing regular file; Windows requires a writable flush handle.
pub(crate) fn sync_file(path: &Path) -> io::Result<()> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    options.write(true);
    options.open(path)?.sync_all()
}

/// fsync a directory so a completed rename survives a crash on POSIX.
///
/// # Errors
///
/// Returns an error when the directory cannot be opened or synced.
#[cfg(unix)]
pub fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Directory fsync is not exposed by the standard library on this platform.
///
/// # Errors
///
/// This implementation never fails.
#[cfg(not(unix))]
pub fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Flush one file's written bytes with a plain `fsync(2)`; std's
/// `sync_data`/`sync_all` take the `F_FULLFSYNC` barrier on Apple.
///
/// # Errors
///
/// Returns the OS error when the sync fails.
#[cfg(unix)]
pub fn fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    nix::unistd::fsync(file.as_raw_fd()).map_err(io::Error::from)
}

/// # Errors
///
/// Returns the underlying I/O error when the sync fails.
#[cfg(not(unix))]
pub fn fsync(file: &File) -> io::Result<()> {
    file.sync_data()
}
