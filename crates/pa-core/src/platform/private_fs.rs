use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd};

/// # Errors
///
/// Returns the open error (a symlinked path answers `ELOOP`, a
/// non-directory `ENOTDIR`).
#[cfg(unix)]
pub fn open_dir_no_follow(path: &Path) -> io::Result<File> {
    let oflag = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let fd = nix::fcntl::open(path, oflag, nix::sys::stat::Mode::empty())?;
    // SAFETY: nix returned a newly-owned raw descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Resolve every symlink in `path` (the ambient agent state directory or
/// artifact root may itself be a symlinked path the host chose) and open the
/// resolved directory: a legitimately symlinked installation keeps working,
/// while the leaf operations against the returned descriptor
/// ([`open_read_at`], [`create_new_private_at`]) still refuse a symlink.
///
/// # Errors
///
/// Returns the resolution or open error (a missing path answers `NotFound`,
/// a symlink loop `ELOOP`).
#[cfg(unix)]
pub fn open_dir_resolved(path: &Path) -> io::Result<File> {
    let resolved = std::fs::canonicalize(path)?;
    open_dir_no_follow(&resolved)
}

/// # Errors
///
/// Returns the open error (a missing leaf answers `NotFound`, a
/// symlinked leaf `ELOOP`).
///
/// The open is nonblocking (`O_NONBLOCK`): a FIFO planted at the leaf is
/// refused by the caller's descriptor-type check instead of blocking the
/// open indefinitely waiting for a writer; a regular file is unaffected.
#[cfg(unix)]
pub fn open_read_at(parent: &File, leaf: &str) -> io::Result<File> {
    open_at(
        parent,
        leaf,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_NONBLOCK
            | nix::fcntl::OFlag::O_CLOEXEC,
    )
}

/// Create `leaf` inside the pinned directory exclusively and owner-only
/// (`O_EXCL`, mode `0600`), refusing a symlink (`O_NOFOLLOW`): the ONE
/// creation path for secrets, so no two writers ever race a partial key and
/// the file is private from its first byte.
///
/// # Errors
///
/// Returns the open error (an existing leaf answers `AlreadyExists`, a
/// symlinked leaf `ELOOP`).
#[cfg(unix)]
pub fn create_new_private_at(parent: &File, leaf: &str) -> io::Result<File> {
    open_at(
        parent,
        leaf,
        nix::fcntl::OFlag::O_WRONLY
            | nix::fcntl::OFlag::O_CREAT
            | nix::fcntl::OFlag::O_EXCL
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
    )
}

#[cfg(unix)]
fn open_at(parent: &File, leaf: &str, oflag: nix::fcntl::OFlag) -> io::Result<File> {
    let mode = nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR;
    let fd = nix::fcntl::openat(Some(parent.as_raw_fd()), leaf, oflag, mode)?;
    // SAFETY: nix returned a newly-owned raw descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Windows arm of [`create_new_private_at`]: see the module note.
///
/// # Errors
///
/// Always fails with [`io::ErrorKind::Unsupported`].
#[cfg(not(unix))]
pub fn create_new_private_at(_parent: &File, _leaf: &str) -> io::Result<File> {
    Err(unsupported())
}

/// # Errors
///
/// Always fails with [`io::ErrorKind::Unsupported`].
#[cfg(not(unix))]
pub fn open_dir_no_follow(_path: &Path) -> io::Result<File> {
    Err(unsupported())
}

/// # Errors
///
/// Always fails with [`io::ErrorKind::Unsupported`].
#[cfg(not(unix))]
pub fn open_read_at(_parent: &File, _leaf: &str) -> io::Result<File> {
    Err(unsupported())
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "handle-pinned private file operations require unix mode bits",
    )
}

/// Create a new owner-only directory (`0700` on Unix) through the platform wall.
///
/// # Errors
///
/// Returns any filesystem creation error (including `AlreadyExists`).
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}
