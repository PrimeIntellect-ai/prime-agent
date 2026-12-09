//! Transport contract for daemon sockets and streams: `AF_UNIX` sockets today, named pipes on
//! Windows later. Callers bind/connect through these traits and never name a concrete socket type.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use anyhow::Result;
// `Context` is used only by the linux `O_PATH` re-anchoring and the
// Windows pipe-name error; a bare import is unused elsewhere.
#[cfg(any(target_os = "linux", windows))]
use anyhow::Context;

/// A full-duplex stream between a client and a daemon endpoint; `split`
/// consumes it into owned halves, and callers hold only the erased halves.
pub trait TransportStream: Send + Sync {
    fn split(self: Box<Self>) -> (Box<dyn AsyncReadHalf>, Box<dyn AsyncWriteHalf>);
}

/// Owned read half of a [`TransportStream`]; blanket-implemented.
pub trait AsyncReadHalf: tokio::io::AsyncRead + Unpin + Send {}
impl<T> AsyncReadHalf for T where T: tokio::io::AsyncRead + Unpin + Send {}

/// Owned write half of a [`TransportStream`]; blanket-implemented.
pub trait AsyncWriteHalf: tokio::io::AsyncWrite + Unpin + Send {}
impl<T> AsyncWriteHalf for T where T: tokio::io::AsyncWrite + Unpin + Send {}

#[cfg(unix)]
impl TransportStream for tokio::net::UnixStream {
    fn split(self: Box<Self>) -> (Box<dyn AsyncReadHalf>, Box<dyn AsyncWriteHalf>) {
        let (reader, writer) = tokio::net::UnixStream::into_split(*self);
        (Box::new(reader), Box::new(writer))
    }
}

/// Future returned by [`TransportListener::accept`].
pub type AcceptFuture<'a> =
    Pin<Box<dyn Future<Output = std::io::Result<Box<dyn TransportStream>>> + Send + 'a>>;

/// A bound transport endpoint that hands out connected streams.
pub trait TransportListener: Send + Sync {
    /// Future-boxed so the trait stays dyn-compatible (RPITIT methods are not).
    fn accept(&self) -> AcceptFuture<'_>;
}

#[cfg(unix)]
impl TransportListener for tokio::net::UnixListener {
    fn accept(&self) -> AcceptFuture<'_> {
        Box::pin(async move {
            let (stream, _address) = self.accept().await?;
            ensure_same_user_accepted_peer(std::os::fd::AsFd::as_fd(&stream))?;
            Ok(Box::new(stream) as Box<dyn TransportStream>)
        })
    }
}

/// Native `AF_UNIX` path capacity, excluding the terminating NUL.
#[cfg(unix)]
const MAX_SUN_PATH: usize = {
    // SAFETY: sockaddr_un contains only integer fields and arrays of integers.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_path.len() - 1
};

/// A kernel-valid `AF_UNIX` address for `bind`/`connect`. Paths within the limit pass through; a
/// longer path is re-anchored through an `O_PATH` descriptor on its parent
/// (`/proc/self/fd/<fd>/<name>`) so the socket file still lands at the original deep location (like
/// TS, surviving deep `TMPDIR` paths). Linux only.
#[cfg(unix)]
pub struct UnixSocketAddress {
    address: std::path::PathBuf,
    /// Holds the directory descriptor open; the re-anchored
    /// `/proc/self/fd` path is valid only while this lives.
    _dir: Option<std::fs::File>,
}

#[cfg(unix)]
impl UnixSocketAddress {
    /// The effective address to hand to `bind`/`connect`.
    fn effective(&self) -> &Path {
        &self.address
    }

    /// Resolve `path` into a kernel-valid `AF_UNIX` address, or fail with the
    /// original path in the message.
    fn new(path: &Path) -> Result<Self> {
        if path.as_os_str().len() <= MAX_SUN_PATH {
            return Ok(Self {
                address: path.to_path_buf(),
                _dir: None,
            });
        }
        #[cfg(target_os = "linux")]
        {
            let (address, dir) = Self::through_dir_fd(path)?;
            Ok(Self {
                address,
                _dir: Some(dir),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            anyhow::bail!(
                "AF_UNIX socket path exceeds the {MAX_SUN_PATH}-byte limit: {}",
                path.display()
            )
        }
    }

    /// Re-anchor a too-long path through `/proc/self/fd/<dir fd>/<file name>`.
    #[cfg(target_os = "linux")]
    fn through_dir_fd(path: &Path) -> Result<(std::path::PathBuf, std::fs::File)> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        // `O_PATH`: an fd that references the directory without read/write
        // access; only `/proc/self/fd` traversal uses it.
        const O_PATH: i32 = 0o200_000;
        let name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("socket path has no file name: {}", path.display()))?;
        let parent = path.parent().ok_or_else(|| {
            anyhow::anyhow!("socket path has no parent directory: {}", path.display())
        })?;
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH)
            .open(parent)
            .with_context(|| format!("open socket directory {}", parent.display()))?;
        let address = std::path::PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            dir.as_raw_fd(),
            name.to_string_lossy()
        ));
        if address.as_os_str().len() > MAX_SUN_PATH {
            anyhow::bail!(
                "AF_UNIX socket path exceeds the {MAX_SUN_PATH}-byte limit: {}",
                path.display()
            );
        }
        Ok((address, dir))
    }
}

/// Verify that a Unix socket's parent directory is a real directory (not a
/// symlink) owned by the current effective user and not group/world-writable.
///
/// # Errors
///
/// Returns `PermissionDenied` when `dir` is a symlink, not a directory, owned
/// by another user, or group/world-writable, or the underlying `lstat` error.
#[cfg(unix)]
pub fn verify_socket_parent_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Socket directory is a symlink or not a directory: {}",
                dir.display()
            ),
        ));
    }
    // SAFETY: geteuid only reads this process's effective uid.
    let uid = unsafe { libc::geteuid() };
    if metadata.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Socket directory {} is owned by uid {}, not the current user (uid {uid})",
                dir.display(),
                metadata.uid()
            ),
        ));
    }
    let mode = metadata.mode() & 0o7777;
    if (mode & 0o022) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Socket directory {} has unsafe permissions {:04o} (must not be group- or world-writable)",
                dir.display(),
                mode
            ),
        ));
    }
    Ok(())
}

/// The directory a socket path is created in.
///
/// A bare relative name such as `daemon.sock` has no parent component (its
/// parent is the empty path), so the file lands in the current working
/// directory; resolve that to `.` so the directory still goes through
/// [`verify_socket_parent_dir`] instead of silently bypassing it.
#[cfg(unix)]
#[must_use]
pub fn socket_parent(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

/// Bind a listening endpoint at `path` (a socket file on Unix).
///
/// # Errors
///
/// Returns an error if the parent directory is unsafe, `path` cannot become a
/// kernel-valid socket address, the listener fails to bind, or restricting the
/// socket to `0o600` fails.
#[cfg(unix)]
pub async fn bind_transport(path: &Path) -> Result<Box<dyn TransportListener>> {
    if let Some(parent) = socket_parent(path) {
        verify_socket_parent_dir(parent)?;
    }
    let address = UnixSocketAddress::new(path)?;
    let listener = tokio::net::UnixListener::bind(address.effective())?;
    if let Err(error) = restrict_bound_socket(path) {
        drop(listener);
        return Err(anyhow::anyhow!(
            "restrict bound socket {}: {error}",
            path.display()
        ));
    }
    Ok(Box::new(listener))
}

/// Restrict the freshly bound socket at `path` to `0o600` without racing a
/// parent-directory swap.
///
/// [`std::fs::set_permissions`] resolves `path` again after the bind, so a
/// local user who can rename the parent directory (possible in a non-sticky
/// shared grandparent) could replace the socket entry with a symlink in the
/// gap and point the mode change at an unrelated file. Pin the verified
/// directory with a descriptor instead: the `fstatat`/`fchmodat` calls resolve
/// the socket name inside that pinned directory, which only this user can
/// write, so the mode change can only land on the socket this process bound.
#[cfg(unix)]
fn restrict_bound_socket(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    fn io_check(call: libc::c_int) -> std::io::Result<()> {
        if call == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    let parent = socket_parent(path).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("socket path has no parent directory: {}", path.display()),
        )
    })?;
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("socket path has no file name: {}", path.display()),
        )
    })?;

    // Pin the verified directory: the descriptor keeps naming that directory
    // inode even if the path is swapped afterwards. `O_DIRECTORY` refuses a
    // replaced FIFO (which would otherwise block the open) and any non-
    // directory entry. On Linux `O_PATH` also drops the read-permission
    // requirement, so an owner-restricted parent such as `0300` still works.
    #[cfg(target_os = "linux")]
    let pin_flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY;
    #[cfg(not(target_os = "linux"))]
    let pin_flags = libc::O_NOFOLLOW | libc::O_DIRECTORY;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(pin_flags)
        .open(parent)?;
    let dir_fd = dir.as_raw_fd();

    // Re-verify the pinned directory: a descriptor cannot be redirected, so
    // these checks cannot be raced by renaming the parent.
    let mut dir_stat: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { io_check(libc::fstat(dir_fd, &raw mut dir_stat))? };
    if (dir_stat.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || dir_stat.st_uid != unsafe { libc::geteuid() }
        || (dir_stat.st_mode & 0o022) != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "socket directory {} changed after verification",
                parent.display()
            ),
        ));
    }

    // The bound socket must be the entry inside the pinned directory: if the
    // parent name was swapped before the bind, the socket landed elsewhere
    // and this lookup fails instead of chmod-ing through the swapped path.
    let cname = std::ffi::CString::new(name.as_bytes())?;
    let mut sock_stat: libc::stat = unsafe { std::mem::zeroed() };
    unsafe {
        io_check(libc::fstatat(
            dir_fd,
            cname.as_ptr(),
            &raw mut sock_stat,
            libc::AT_SYMLINK_NOFOLLOW,
        ))?;
    };
    if (sock_stat.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "socket path {} does not name the bound socket",
                path.display()
            ),
        ));
    }

    // `fchmodat` resolves the name inside the pinned directory, which only
    // this user can write, so the mode change cannot follow a planted
    // symlink. On failure the stale entry is removed the same way:
    // `unlinkat` through the pinned descriptor cannot follow a swapped
    // parent into another directory and delete an unrelated file.
    if let Err(error) = unsafe { io_check(libc::fchmodat(dir_fd, cname.as_ptr(), 0o600, 0)) } {
        let _ = unsafe { libc::unlinkat(dir_fd, cname.as_ptr(), 0) };
        return Err(error);
    }
    Ok(())
}

/// Connect to the endpoint at `path` asynchronously.
///
/// # Errors
///
/// Returns an error if `path` cannot become a kernel-valid socket address or the connection fails.
#[cfg(unix)]
pub async fn connect_transport(path: &Path) -> Result<Box<dyn TransportStream>> {
    let address = UnixSocketAddress::new(path)?;
    let stream = tokio::net::UnixStream::connect(address.effective()).await?;
    ensure_same_user_peer(std::os::fd::AsFd::as_fd(&stream), path)?;
    Ok(Box::new(stream))
}

#[cfg(unix)]
fn verify_peer_uid(
    peer_uid: libc::uid_t,
    expected_uid: libc::uid_t,
    description: &str,
) -> std::io::Result<()> {
    if peer_uid != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{description} uid {peer_uid}, not the current user (uid {expected_uid})"),
        ));
    }
    Ok(())
}

/// Refuse a socket served by another user's process: whoever controls the
/// socket's directory could otherwise answer as the daemon.
#[cfg(unix)]
fn ensure_same_user_peer(fd: std::os::fd::BorrowedFd<'_>, path: &Path) -> std::io::Result<()> {
    let peer = peer_uid(fd)?;
    // SAFETY: geteuid only reads this process's effective uid.
    let uid = unsafe { libc::geteuid() };
    verify_peer_uid(
        peer,
        uid,
        &format!("Socket {} is served by", path.display()),
    )
}

/// Refuse an accepted Unix peer owned by another user before reading any bytes.
#[cfg(unix)]
fn ensure_same_user_accepted_peer(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<()> {
    let peer = peer_uid(fd)?;
    // SAFETY: geteuid only reads this process's effective uid.
    let uid = unsafe { libc::geteuid() };
    verify_peer_uid(peer, uid, "Rejected daemon connection from")
}

#[cfg(target_os = "linux")]
fn peer_uid(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    // `ucred` is 12 bytes.
    #[allow(clippy::cast_possible_truncation)]
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes at most `len` bytes into `cred`.
    let status = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn peer_uid(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid writes the peer's ids into the two locals.
    if unsafe { libc::getpeereid(fd.as_raw_fd(), &raw mut uid, &raw mut gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(uid)
}

/// Definitive nonblocking Unix listener refusal, used by the exit cleanup.
/// A saturated backlog can yield `EAGAIN` on Linux rather than a completed
/// connect. Only `ConnectionRefused` permits unlink; all unknown outcomes fail
/// closed. Reuse the transport's long-path re-anchor so deep socket paths
/// retain their stale-cleanup behavior.
///
/// The refused verdict is definitive on Linux only: on macOS and the BSDs a
/// saturated listen queue ALSO refuses the connect, so a live successor that
/// filled its backlog is indistinguishable from a dead path by this probe.
/// There the function never claims closure (the exit cleanup preserves the
/// path; the next bind's stale-socket prepare cleans a file nothing serves).
#[cfg(unix)]
#[must_use]
pub fn unix_listener_definitely_closed(path: &Path) -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(effective) = UnixSocketAddress::new(path) else {
            return false;
        };
        let Ok(address) = socket2::SockAddr::unix(effective.effective()) else {
            return false;
        };
        let Ok(socket) = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
        else {
            return false;
        };
        if socket.set_nonblocking(true).is_err() {
            return false;
        }
        matches!(
            socket.connect(&address),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused
        )
    }
}

#[cfg(windows)]
impl TransportListener for super::windows_pipe::NamedPipeListener {
    fn accept(&self) -> AcceptFuture<'_> {
        Box::pin(async move {
            let server = self.accept().await?;
            Ok(Box::new(server) as Box<dyn TransportStream>)
        })
    }
}

#[cfg(windows)]
impl TransportStream for tokio::net::windows::named_pipe::NamedPipeServer {
    fn split(self: Box<Self>) -> (Box<dyn AsyncReadHalf>, Box<dyn AsyncWriteHalf>) {
        let (reader, writer) = tokio::io::split(*self);
        (Box::new(reader), Box::new(writer))
    }
}

#[cfg(windows)]
impl TransportStream for tokio::net::windows::named_pipe::NamedPipeClient {
    fn split(self: Box<Self>) -> (Box<dyn AsyncReadHalf>, Box<dyn AsyncWriteHalf>) {
        let (reader, writer) = tokio::io::split(*self);
        (Box::new(reader), Box::new(writer))
    }
}

/// The pipe name handed to `CreateNamedPipe`/`CreateFile` (must be UTF-8): an existing pipe path
/// passes through - the local `\\.\pipe\`/ `\\?\pipe\` and remote `\\server\pipe\` forms,
/// case-insensitively like the pipe namespace; clients refuse the remote form before dialing. Any
/// other explicit path (a unix-style socket path) is derived deterministically: resolved absolute
/// spelling, lowercased, so bind and connect name the same endpoint.
#[cfg(windows)]
fn pipe_name(path: &Path) -> Result<String> {
    let raw = path
        .to_str()
        .with_context(|| format!("pipe name is not UTF-8: {}", path.display()))?;
    if is_pipe_path(&raw.to_ascii_lowercase()) {
        return Ok(raw.to_string());
    }
    let absolute = if path.is_relative() {
        std::env::current_dir()
            .with_context(|| format!("resolve the relative socket path {}", path.display()))?
            .join(path)
    } else {
        path.to_path_buf()
    };
    let normalized = absolute
        .to_str()
        .with_context(|| format!("pipe name is not UTF-8: {}", absolute.display()))?
        .to_ascii_lowercase();
    Ok(format!(
        r"\\.\pipe\prime-agent-explicit-{:016x}",
        fnv1a64(&normalized)
    ))
}

/// Whether `raw` (already lowercased) is a pipe path the Windows APIs
/// accept as-is: the local forms or the remote `\\server\pipe\` form.
#[cfg(windows)]
fn is_pipe_path(raw: &str) -> bool {
    if raw.starts_with(r"\\.\pipe\") || raw.starts_with(r"\\?\pipe\") {
        return true;
    }
    raw.strip_prefix(r"\\")
        .and_then(|rest| rest.split_once(['\\', '/']))
        .is_some_and(|(server, tail)| {
            !server.is_empty() && tail.split(['\\', '/']).next() == Some("pipe")
        })
}

/// FNV-1a over the raw path bytes: the derivation key for [`pipe_name`]
/// (dependency-free and stable).
#[cfg(windows)]
fn fnv1a64(bytes: &str) -> u64 {
    bytes.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Bind a listening endpoint at `path` (a named pipe on Windows).
///
/// # Errors
///
/// Returns an error when `path` is not valid UTF-8 or the named-pipe listener cannot be created.
#[cfg(windows)]
pub async fn bind_transport(path: &Path) -> Result<Box<dyn TransportListener>> {
    let name = pipe_name(path)?;
    let listener = super::windows_pipe::NamedPipeListener::bind(&name)?;
    Ok(Box::new(listener))
}

/// Connect to the endpoint at `path` asynchronously.
///
/// # Errors
///
/// Returns an error when `path` is not valid UTF-8 or the connection attempt fails, including the
/// busy-instance retry window.
#[cfg(windows)]
pub async fn connect_transport(path: &Path) -> Result<Box<dyn TransportStream>> {
    let name = pipe_name(path)?;
    let client = super::windows_pipe::connect(&name).await?;
    Ok(Box::new(client))
}

/// A blocking full-duplex stream, for the CLI's one-shot command client.
pub trait BlockingTransportStream:
    std::fmt::Debug + std::io::Read + std::io::Write + Send + Sync
{
    /// Duplicate the underlying handle so reads and writes can proceed on separate owned halves.
    ///
    /// # Errors
    ///
    /// Returns an error if the handle cannot be duplicated.
    fn try_clone_box(&self) -> std::io::Result<Box<dyn BlockingTransportStream>>;
    /// Deadline a pending read (poll granularity for deadline-driven waits).
    ///
    /// # Errors
    ///
    /// Returns an error if setting the read deadline on the underlying stream fails.
    fn set_read_timeout(&self, timeout: std::time::Duration) -> std::io::Result<()>;
}

#[cfg(unix)]
impl BlockingTransportStream for std::os::unix::net::UnixStream {
    fn try_clone_box(&self) -> std::io::Result<Box<dyn BlockingTransportStream>> {
        Ok(Box::new(self.try_clone()?))
    }

    fn set_read_timeout(&self, timeout: std::time::Duration) -> std::io::Result<()> {
        std::os::unix::net::UnixStream::set_read_timeout(self, Some(timeout))
    }
}

/// Connect to the endpoint at `path`, blocking until connected.
///
/// # Errors
///
/// Returns an error if `path` cannot become a kernel-valid socket address or the blocking
/// connection fails.
#[cfg(unix)]
pub fn connect_blocking(path: &Path) -> std::io::Result<Box<dyn BlockingTransportStream>> {
    let address = UnixSocketAddress::new(path).map_err(std::io::Error::other)?;
    let stream = std::os::unix::net::UnixStream::connect(address.effective())?;
    ensure_same_user_peer(std::os::fd::AsFd::as_fd(&stream), path)?;
    Ok(Box::new(stream))
}

/// Connect to the endpoint at `path`, blocking until connected.
///
/// # Errors
///
/// Returns an error when `path` is not valid UTF-8 or the blocking connection fails.
#[cfg(windows)]
pub fn connect_blocking(path: &Path) -> std::io::Result<Box<dyn BlockingTransportStream>> {
    let name = pipe_name(path).map_err(std::io::Error::other)?;
    let client = super::windows_pipe::BlockingPipeClient::connect(&name)?;
    Ok(Box::new(client))
}

/// Test-only serialization for tests that change the process-wide working
/// directory: every such test locks the same mutex, so concurrent tests can
/// neither observe nor restore a foreign directory.
#[cfg(test)]
mod cwd_test_support {
    use std::path::PathBuf;
    use std::sync::Mutex;

    static CWD_LOCK: Mutex<()> = Mutex::new(());

    /// Holds the shared cwd lock and restores the previous working directory
    /// on drop (including panic paths).
    pub struct CwdGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: PathBuf,
    }

    impl CwdGuard {
        /// Capture the current directory under the lock: no other
        /// cwd-mutating test can switch it between capture and restore.
        pub fn capture() -> Self {
            let lock = CWD_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::env::current_dir().expect("current dir");
            Self {
                _lock: lock,
                previous,
            }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.previous);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::FileTypeExt;

    /// A directory whose full path length is exactly `target` bytes; falls
    /// back to `/tmp` when the ambient `TMPDIR` is already too deep.
    fn dir_of_exact_len(tag: &str, target: usize) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let tag = format!("pa-transport-sun-path-{tag}");
        let base = std::env::temp_dir().join(&tag);
        let base = if base.as_os_str().len() + 21 <= target {
            base
        } else {
            std::path::Path::new("/tmp").join(&tag)
        };
        let mut dir = base;
        // Keep at least one byte of room for a file name after the separator.
        while dir.as_os_str().len() + 22 <= target {
            dir = dir.join("d".repeat(20));
        }
        // Pad one final component: appending adds a separator plus the name.
        let pad = target
            .checked_sub(dir.as_os_str().len() + 1)
            .expect("base must leave room for a file name");
        dir = dir.join("d".repeat(pad));
        assert_eq!(dir.as_os_str().len(), target);
        std::fs::create_dir_all(&dir).expect("create deep dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("restrict deep dir");
        dir
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn over_limit_paths_bind_connect_and_land_in_place() {
        use tokio::io::AsyncReadExt;
        let dir = dir_of_exact_len("roundtrip", 120);
        let socket = dir.join("worker-test.sock");
        let _ = std::fs::remove_file(&socket);
        assert!(socket.as_os_str().len() > MAX_SUN_PATH);

        bind_transport(&socket)
            .await
            .expect("bind through the limit");
        assert!(std::fs::symlink_metadata(&socket)
            .expect("socket file at the original deep path")
            .file_type()
            .is_socket());
        // A second bind on the live socket must fail (address in use), not
        // silently re-anchor somewhere else.
        assert!(bind_transport(&socket).await.is_err());
        std::fs::remove_file(&socket).expect("cleanup for rebind");

        let listener =
            tokio::net::UnixListener::bind(UnixSocketAddress::new(&socket).unwrap().effective())
                .expect("rebind address");
        let connect_path = socket.clone();
        let connect = tokio::spawn(async move {
            connect_transport(&connect_path)
                .await
                .expect("connect through the limit")
        });
        let (server, _) = listener.accept().await.expect("accept");
        let client = connect.await.expect("client task");
        // Round-trip one write to prove the pair is the same socket.
        let (mut reader, _writer) = client.split();
        server.writable().await.expect("server writable");
        server.try_write(b"ping").expect("server write");
        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).await.expect("client read");
        assert_eq!(&buf, b"ping");
        let _ = std::fs::remove_file(&socket);
    }

    #[tokio::test]
    async fn paths_at_the_limit_bind_directly() {
        let dir = dir_of_exact_len("boundary", 96);
        let name = "x".repeat(MAX_SUN_PATH - dir.as_os_str().len() - 1);
        let socket = dir.join(name);
        assert_eq!(socket.as_os_str().len(), MAX_SUN_PATH);
        bind_transport(&socket)
            .await
            .expect("bind at exactly the limit");
        let _ = std::fs::remove_file(&socket);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn paths_one_byte_over_the_native_limit_are_rejected() {
        let path = std::path::PathBuf::from(format!("/{}", "x".repeat(MAX_SUN_PATH)));
        assert!(UnixSocketAddress::new(&path).is_err(), "over native limit");
    }

    #[tokio::test]
    async fn over_limit_paths_without_a_short_name_error_clearly() {
        let dir = dir_of_exact_len("toolong", 120);
        let socket = dir.join("n".repeat(120));
        assert!(socket.as_os_str().len() > MAX_SUN_PATH);
        let error = bind_transport(&socket)
            .await
            .err()
            .expect("no short address exists");
        assert!(error.to_string().contains("exceeds"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_peer_uid_accepts_matching_and_rejects_mismatched_uid() {
        verify_peer_uid(1000, 1000, "Rejected daemon connection from")
            .expect("same uid must be accepted");
        let error = verify_peer_uid(2000, 1000, "Rejected daemon connection from")
            .expect_err("different uid must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("2000"));
        assert!(error.to_string().contains("1000"));
    }

    #[tokio::test]
    async fn accept_authenticates_same_user_peer_and_restricts_socket_mode() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = dir_of_exact_len("peer-auth", 64);
        let socket = dir.join("daemon.sock");
        let _ = std::fs::remove_file(&socket);

        let listener = bind_transport(&socket).await.expect("bind");
        let mode = std::fs::symlink_metadata(&socket)
            .expect("stat socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "bound socket must be restricted to 0600");

        let connect_path = socket.clone();
        let client_task =
            tokio::spawn(async move { connect_transport(&connect_path).await.expect("connect") });
        let server = listener.accept().await.expect("same-user peer accepted");
        let client = client_task.await.expect("client join");

        let (_sr, mut sw) = server.split();
        let (mut cr, _cw) = client.split();
        sw.write_all(b"ok").await.expect("server write");
        let mut buf = [0u8; 2];
        cr.read_exact(&mut buf).await.expect("client read");
        assert_eq!(&buf, b"ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bind_transport_rejects_group_or_world_writable_parent_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = dir_of_exact_len("unsafe-parent", 64);
        for mode in [0o775, 0o777] {
            let unsafe_sub = dir.join(format!("mode-{mode:o}"));
            let _ = std::fs::remove_dir_all(&unsafe_sub);
            std::fs::create_dir(&unsafe_sub).expect("create subdir");
            std::fs::set_permissions(&unsafe_sub, std::fs::Permissions::from_mode(mode))
                .expect("chmod unsafe subdir");
            let socket = unsafe_sub.join("daemon.sock");
            let error = bind_transport(&socket)
                .await
                .err()
                .expect("unsafe parent dir must be rejected");
            assert!(
                error.to_string().contains("unsafe permissions"),
                "expected unsafe permissions error for mode {mode:o}: {error}"
            );
            assert!(!socket.exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bare relative socket name has no parent component, so its parent
    /// directory is the current working directory: a world-writable cwd
    /// must be refused exactly like `./daemon.sock` is, not silently skip
    /// validation.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn bind_transport_rejects_bare_relative_path_in_unsafe_cwd() {
        use std::os::unix::fs::PermissionsExt;

        // The current directory is process-global: the shared guard locks
        // out every other cwd-mutating test in this binary across the
        // awaited binds and restores the directory on exit.
        let _guard = super::cwd_test_support::CwdGuard::capture();

        let dir = std::env::temp_dir().join(format!(
            "pa-transport-relative-unsafe-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create cwd");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777))
            .expect("chmod cwd world-writable");
        std::env::set_current_dir(&dir).expect("chdir into unsafe cwd");

        for spelling in ["daemon.sock", "./daemon.sock"] {
            let error = bind_transport(Path::new(spelling))
                .await
                .err()
                .unwrap_or_else(|| panic!("{spelling} in an unsafe cwd must be rejected"));
            assert!(
                error.to_string().contains("unsafe permissions"),
                "expected unsafe permissions error for {spelling}: {error}"
            );
        }
        assert!(
            !Path::new("daemon.sock").exists(),
            "no socket file must be created in the unsafe cwd"
        );

        // With a restricted cwd the same bare relative name binds fine.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("restrict cwd");
        drop(
            bind_transport(Path::new("daemon.sock"))
                .await
                .expect("bind"),
        );
        let _ = std::fs::remove_file("daemon.sock");
        std::env::set_current_dir("/").expect("leave the temp cwd before cleanup");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, windows))]
mod pipe_name_tests {
    use super::{fnv1a64, pipe_name};
    use std::path::Path;

    #[test]
    fn pipe_namespace_names_pass_through_unchanged() {
        let fixed = Path::new(r"\\.\pipe\prime-agent-daemon");
        assert_eq!(pipe_name(fixed).unwrap(), r"\\.\pipe\prime-agent-daemon");
        let worker = Path::new(r"\\.\pipe\prime-agent-worker-abc123-0123456789ab");
        assert_eq!(
            pipe_name(worker).unwrap(),
            r"\\.\pipe\prime-agent-worker-abc123-0123456789ab"
        );
        let upper = Path::new(r"\\.\PIPE\prime-agent-daemon");
        assert_eq!(pipe_name(upper).unwrap(), r"\\.\PIPE\prime-agent-daemon");
        let remote = Path::new(r"\\fileserver\pipe\prime-agent");
        assert_eq!(pipe_name(remote).unwrap(), r"\\fileserver\pipe\prime-agent");
    }

    #[test]
    fn fnv1a64_is_stable() {
        // FNV-1a("a") with the 64-bit offset basis and prime, for the record.
        assert_eq!(fnv1a64("a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn equivalent_path_spellings_derive_the_same_pipe() {
        let a = pipe_name(Path::new(r"C:\Temp\daemon.sock")).expect("derives");
        let b = pipe_name(Path::new(r"c:\temp\DAEMON.SOCK")).expect("derives");
        assert_eq!(a, b, "case is normalized before hashing");
        assert!(a.starts_with(r"\\.\pipe\prime-agent-explicit-"), "{a}");
        let other = pipe_name(Path::new(r"C:\Temp\other\daemon.sock")).expect("derives");
        assert_ne!(a, other, "distinct paths derive distinct pipes");
    }

    #[test]
    fn relative_paths_derive_per_working_directory() {
        // The current directory is process-global: the shared guard locks
        // out every other cwd-mutating test in this binary and restores the
        // directory on exit.
        let _guard = super::cwd_test_support::CwdGuard::capture();
        let first = tempfile_dir();
        std::env::set_current_dir(&first).expect("chdir first");
        let here = pipe_name(Path::new("daemon.sock")).expect("derives");
        let second = tempfile_dir();
        std::env::set_current_dir(&second).expect("chdir second");
        let elsewhere = pipe_name(Path::new("daemon.sock")).expect("derives");
        assert_ne!(
            here, elsewhere,
            "the same relative name derives per working directory"
        );
        assert!(
            here.starts_with(r"\\.\pipe\prime-agent-explicit-"),
            "{here}"
        );
    }

    /// A fresh directory to chdir into for the relative-path pin.
    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-pipe-name-cwd-{}", uuid_like()));
        std::fs::create_dir_all(&dir).expect("create the cwd pin dir");
        dir
    }

    /// Per-call unique suffix without a uuid dependency: the process id plus a monotonic counter.
    fn uuid_like() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let next = COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        (u64::from(std::process::id()) << 32) | next
    }
}
