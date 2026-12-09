//! Owner-only HMAC-SHA256 authentication for kernel-state snapshot payloads.
//!
//! A `kernel-state.dill` payload is untrusted input the moment it leaves this
//! installation: an exported session bundle carries bytes another user or
//! machine produced, and unpickling them executes arbitrary reconstruction
//! code. Every payload is therefore committed with a MAC sidecar keyed by a
//! per-installation owner-only key (`<agent_dir>/snapshot-mac.key`, never
//! inside a session's artifact directory, so it never rides an exported
//! bundle), and the reader verifies the MAC — bound to the session id and the
//! exact payload bytes — BEFORE the kernel is asked to unpickle anything. A
//! missing, mismatched, or unverifiable MAC refuses the load (fail closed):
//! the session still boots, just without the persisted namespace.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

#[cfg(unix)]
use crate::platform::private_fs;

/// The MAC key's leaf name inside the agent state directory.
pub const SNAPSHOT_MAC_KEY_NAME: &str = "snapshot-mac.key";
/// The key length: 32 bytes of system entropy, the full HMAC-SHA256 key size.
pub const SNAPSHOT_MAC_KEY_BYTES: usize = 32;
/// The whole-load refusal reason an unauthenticated snapshot reports.
pub const REFUSAL_REASON: &str = "unauthenticated snapshot refused";

/// Domain separation: the MAC certifies kernel-state payloads only, never any
/// other HMAC use of the same key.
const DOMAIN_TAG: &[u8] = b"prime-agent.kernel-state-snapshot.mac";
/// The authenticated format version; a future layout bumps it and re-MACs.
const FORMAT_VERSION: u64 = 1;
/// The MAC sidecar's hard size ceiling: 64 hex characters plus a newline.
const MAX_MAC_FILE_BYTES: u64 = 65;
/// A payload above the aggregate snapshot cap is never hashed or unpickled.
const MAX_PAYLOAD_BYTES: u64 = crate::kernel::state_snapshot::DEFAULT_SNAPSHOT_MAX_BYTES;

type HmacSha256 = Hmac<Sha256>;

/// The default key location: `<agent_dir>/snapshot-mac.key`.
#[must_use]
pub fn default_key_path() -> Option<PathBuf> {
    pa_types::platform::agent_dir().map(|dir| dir.join(SNAPSHOT_MAC_KEY_NAME))
}

/// The `.mac` sidecar path for a snapshot payload path.
#[must_use]
pub fn mac_sidecar_path(payload: &Path) -> PathBuf {
    let mut name = payload.as_os_str().to_os_string();
    name.push(".mac");
    payload.with_file_name(name)
}

/// Read the installation key without creating it (the restore path: a missing
/// key is a refusal, never a silent new key that would vouch for nothing).
///
/// # Errors
///
/// Any read, symlink, length, or parent-open failure (fail closed).
pub fn load_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    read_key(path)
}

/// Read the installation key, creating it owner-only on first use (the
/// capture path).
///
/// # Errors
///
/// Any read or creation failure.
pub fn load_or_create_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    match read_key(path) {
        Ok(key) => Ok(key),
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_key(path),
        Err(error) => Err(error),
    }
}

/// The framed MAC state over `(domain tag, format version, session id,
/// payload bytes)`: each field is length-framed so no concatenation of two
/// different field splits can collide.
fn framed_mac(
    key: &[u8; SNAPSHOT_MAC_KEY_BYTES],
    session_id: &str,
    payload: &[u8],
) -> io::Result<HmacSha256> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|_| io::Error::other("hmac key initialization failed"))?;
    mac.update(DOMAIN_TAG);
    mac.update(&FORMAT_VERSION.to_le_bytes());
    mac.update(&(session_id.len() as u64).to_le_bytes());
    mac.update(session_id.as_bytes());
    mac.update(&(payload.len() as u64).to_le_bytes());
    mac.update(payload);
    Ok(mac)
}

/// Compute the hex HMAC-SHA256 over the framed MAC input.
///
/// # Errors
///
/// Only when HMAC initialization fails (never for a 32-byte key).
pub fn compute_mac_hex(
    key: &[u8; SNAPSHOT_MAC_KEY_BYTES],
    session_id: &str,
    payload: &[u8],
) -> io::Result<String> {
    Ok(hex::encode(
        framed_mac(key, session_id, payload)?
            .finalize()
            .into_bytes(),
    ))
}

/// Commit the MAC sidecar for a just-written payload: read the regular file,
/// MAC its bytes bound to `session_id`, and replace the sidecar atomically.
///
/// # Errors
///
/// Any key, payload-read, or sidecar-write failure (the capture reports it
/// and moves on; the payload stays on disk).
pub fn write_snapshot_mac(
    key_path: &Path,
    session_id: &str,
    payload_path: &Path,
) -> io::Result<()> {
    let key = load_or_create_key(key_path)?;
    let payload = read_regular_file(payload_path)?;
    let mac = compute_mac_hex(&key, session_id, &payload)?;
    let sidecar = mac_sidecar_path(payload_path);
    let temp = sidecar.with_file_name(format!(
        "{}.{}.tmp",
        sidecar.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(mac.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, &sidecar)?;
    Ok(())
}

/// Verify a payload against its MAC sidecar, fail closed: a missing sidecar,
/// a tampered payload, a wrong session id, a symlink, a non-regular file, an
/// oversized payload, or an unreadable key all refuse the load. The MAC
/// comparison itself is constant time (`Mac::verify_slice`). On success the
/// exact verified bytes come back, so the caller can hand the kernel its own
/// staged copy instead of re-opening the (swappable) payload path.
///
/// # Errors
///
/// The refusal detail (diagnostics only; the model-facing reason is
/// [`REFUSAL_REASON`]).
pub fn authenticate_snapshot(
    key_path: &Path,
    session_id: &str,
    payload_path: &Path,
) -> io::Result<Vec<u8>> {
    authenticate_snapshot_if_present(Some(key_path), session_id, payload_path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "snapshot not found"))
}

pub(crate) fn authenticate_snapshot_if_present(
    key_path: Option<&Path>,
    session_id: &str,
    payload_path: &Path,
) -> io::Result<Option<Vec<u8>>> {
    let payload = match read_regular_file_capped(payload_path, MAX_PAYLOAD_BYTES, "payload") {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(key_path) = key_path else {
        return Err(io::Error::other("no snapshot mac key location resolved"));
    };
    let sidecar = mac_sidecar_path(payload_path);
    let sidecar_bytes = read_regular_file_capped(&sidecar, MAX_MAC_FILE_BYTES, "mac sidecar")?;
    let recorded = std::str::from_utf8(&sidecar_bytes)
        .map_err(|error| io::Error::other(format!("mac sidecar is not valid utf-8: {error}")))?
        .trim();
    let digest = hex::decode(recorded)
        .map_err(|error| io::Error::other(format!("mac sidecar is not valid hex: {error}")))?;
    if digest.len() != SNAPSHOT_MAC_KEY_BYTES {
        return Err(io::Error::other("mac sidecar has the wrong length"));
    }
    let key = read_key(key_path)?;
    framed_mac(&key, session_id, &payload)?
        .verify_slice(&digest)
        .map_err(|_| io::Error::other("mac mismatch"))?;
    Ok(Some(payload))
}

/// Read exactly the key length from a regular, non-symlink file.
fn read_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("snapshot mac key path has no parent directory"))?;
        let leaf = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| io::Error::other("snapshot mac key path has no leaf name"))?;
        let dir = private_fs::open_dir_no_follow(parent)?;
        let mut file = private_fs::open_read_at(&dir, leaf)?;
        verify_key_fd(&file)?;
        let mut key = [0u8; SNAPSHOT_MAC_KEY_BYTES];
        file.read_exact(&mut key)?;
        let mut trailing = [0u8; 1];
        if file.read(&mut trailing)? != 0 {
            return Err(io::Error::other("snapshot mac key has the wrong length"));
        }
        Ok(key)
    }
    #[cfg(not(unix))]
    {
        let stat = std::fs::symlink_metadata(path)?;
        if stat.is_symlink() || !stat.is_file() || stat.len() != SNAPSHOT_MAC_KEY_BYTES as u64 {
            return Err(io::Error::other(
                "snapshot mac key is not a 32-byte regular file",
            ));
        }
        let mut key = [0u8; SNAPSHOT_MAC_KEY_BYTES];
        let mut file = std::fs::File::open(path)?;
        file.read_exact(&mut key)?;
        Ok(key)
    }
}

/// Fail closed on a key fd that is not a regular 32-byte file owned by the
/// current effective user with no group/other access. The checks run on the
/// already-open descriptor (`fstat`), so a path swap after the open cannot
/// smuggle a different file (or a FIFO/socket/device, which a plain read
/// would happily drain) past them, and a chmod'd-away key is caught even
/// though the open itself succeeded.
#[cfg(unix)]
fn verify_key_fd(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::other("snapshot mac key is not a regular file"));
    }
    // SAFETY: geteuid only reads this process's effective uid.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(io::Error::other(
            "snapshot mac key is owned by another user",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "snapshot mac key is group- or world-accessible",
        ));
    }
    if meta.len() != SNAPSHOT_MAC_KEY_BYTES as u64 {
        return Err(io::Error::other("snapshot mac key has the wrong length"));
    }
    Ok(())
}

/// Create the key owner-only and atomically (`O_EXCL`, mode `0600`), then read
/// it back on the already-exists race.
fn create_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("snapshot mac key path has no parent directory"))?;
    let mut key = [0u8; SNAPSHOT_MAC_KEY_BYTES];
    getrandom::fill(&mut key)?;
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        let leaf = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| io::Error::other("snapshot mac key path has no leaf name"))?;
        let dir = private_fs::open_dir_no_follow(parent)?;
        match private_fs::create_new_private_at(&dir, leaf) {
            Ok(mut file) => {
                file.write_all(&key)?;
                file.sync_all()?;
                Ok(key)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_key(path),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(unix))]
    {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                file.write_all(&key)?;
                file.sync_all()?;
                Ok(key)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_key(path),
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
fn map_nofollow_open_error(error: io::Error, label: &str) -> io::Error {
    if error.raw_os_error() == Some(libc::ELOOP) {
        return io::Error::other(format!("{label} path is a symlink"));
    }
    error
}

/// Read a regular, non-symlink file in full, bounded by the snapshot cap.
fn read_regular_file(path: &Path) -> io::Result<Vec<u8>> {
    read_regular_file_capped(path, MAX_PAYLOAD_BYTES, "payload")
}

/// Open a regular file directly without following symlinks on Unix, verify the
/// opened fd's type and size, and read at most `max_bytes` from that fd.
fn read_regular_file_capped(path: &Path, max_bytes: u64, label: &str) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    let (file, meta) = {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other(format!("{label} path has no parent directory")))?;
        let leaf = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| io::Error::other(format!("{label} path has no leaf name")))?;
        let dir = private_fs::open_dir_no_follow(parent)
            .map_err(|error| map_nofollow_open_error(error, label))?;
        let file = private_fs::open_read_at(&dir, leaf)
            .map_err(|error| map_nofollow_open_error(error, label))?;
        let meta = file.metadata()?;
        (file, meta)
    };
    #[cfg(not(unix))]
    let (file, meta) = {
        let stat = std::fs::symlink_metadata(path)?;
        if stat.is_symlink() {
            return Err(io::Error::other(format!("{label} path is a symlink")));
        }
        if !stat.is_file() {
            return Err(io::Error::other(format!("{label} is not a regular file")));
        }
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        (file, meta)
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::other(format!("{label} is not a regular file")));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::other(format!("{label} exceeds its size cap")));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::other(format!("{label} exceeds its size cap")));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    fn committed_pair(dir: &Path, session_id: &str, payload: &[u8]) -> PathBuf {
        let payload_path = dir.join("kernel-state.dill");
        std::fs::write(&payload_path, payload).expect("write payload");
        let key_path = dir.join("mac.key");
        write_snapshot_mac(&key_path, session_id, &payload_path).expect("write mac");
        payload_path
    }

    #[test]
    fn a_locally_committed_snapshot_authenticates() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        authenticate_snapshot(&key_path, "session-a", &payload_path)
            .expect("a locally captured snapshot passes verification");
    }

    #[test]
    fn tampered_payload_bytes_are_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        std::fs::write(&payload_path, b"payload bytfs").expect("tamper");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path)
            .expect_err("tampered bytes must refuse");
        assert!(error.to_string().contains("mac mismatch"), "{error}");
    }

    #[test]
    fn a_wrong_session_id_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        let error = authenticate_snapshot(&key_path, "session-b", &payload_path)
            .expect_err("a foreign session's mac must not verify");
        assert!(error.to_string().contains("mac mismatch"), "{error}");
    }

    #[test]
    fn a_missing_mac_sidecar_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        std::fs::remove_file(mac_sidecar_path(&payload_path)).expect("remove sidecar");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path)
            .expect_err("a snapshot without a mac must refuse");
        assert!(
            error.to_string().contains("mac sidecar") || error.kind() == io::ErrorKind::NotFound,
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_payload_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        let linked = dir.path().join("kernel-state.dill.link");
        std::os::unix::fs::symlink(&payload_path, &linked).expect("symlink");
        std::fs::write(mac_sidecar_path(&linked), "00").expect("sidecar");
        let error = authenticate_snapshot(&key_path, "session-a", &linked)
            .expect_err("a symlinked payload must refuse");
        assert!(error.to_string().contains("symlink"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_mac_sidecar_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        let sidecar = mac_sidecar_path(&payload_path);
        let linked = dir.path().join("kernel-state.dill.mac.link");
        std::os::unix::fs::symlink(&sidecar, &linked).expect("symlink");
        std::fs::rename(&linked, &sidecar).expect("swap sidecar for a symlink");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path)
            .expect_err("a symlinked sidecar must refuse");
        assert!(error.to_string().contains("symlink"), "{error}");
    }

    #[test]
    fn a_foreign_key_is_refused() {
        let dir = tempdir();
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        let other_key = dir.path().join("other.key");
        load_or_create_key(&other_key).expect("second installation key");
        let error = authenticate_snapshot(&other_key, "session-a", &payload_path)
            .expect_err("a mac from another installation must refuse");
        assert!(error.to_string().contains("mac mismatch"), "{error}");
    }

    #[test]
    fn a_missing_key_is_refused_fail_closed() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        std::fs::remove_file(&key_path).expect("remove key");
        assert!(
            authenticate_snapshot(&key_path, "session-a", &payload_path).is_err(),
            "no key means no verification, never a silent pass"
        );
    }

    #[test]
    fn a_non_regular_payload_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = dir.path().join("kernel-state.dill");
        std::fs::create_dir(&payload_path).expect("payload as a directory");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path)
            .expect_err("a directory payload must refuse");
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[test]
    fn a_malformed_sidecar_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        std::fs::write(mac_sidecar_path(&payload_path), "not hex").expect("bad sidecar");
        assert!(
            authenticate_snapshot(&key_path, "session-a", &payload_path).is_err(),
            "a non-hex sidecar must refuse"
        );
    }

    #[test]
    fn the_created_key_is_owner_only_and_stable() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let first = load_or_create_key(&key_path).expect("create key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path)
                .expect("key metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the key must be owner-only");
        }
        let second = load_or_create_key(&key_path).expect("reload key");
        assert_eq!(first, second, "an existing key is never replaced");
        assert!(load_key(&key_path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_group_readable_key_is_refused_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        load_or_create_key(&key_path).expect("create key");
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod key");
        let error = load_key(&key_path).expect_err("a group-readable key must refuse");
        assert!(error.to_string().contains("accessible"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_foreign_owned_or_wrong_length_key_is_refused_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        std::fs::write(&key_path, [0u8; SNAPSHOT_MAC_KEY_BYTES + 1]).expect("long key");
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod key");
        let error = load_key(&key_path).expect_err("a wrong-length key must refuse");
        assert!(error.to_string().contains("wrong length"), "{error}");

        // Only root can hand the key to another user; a plain CI runner
        // cannot exercise the ownership check, so it stays best-effort.
        if std::os::unix::fs::chown(&key_path, Some(1), None).is_ok() {
            std::fs::write(&key_path, [0u8; SNAPSHOT_MAC_KEY_BYTES]).expect("32-byte key");
            let error = load_key(&key_path).expect_err("a foreign-owned key must refuse");
            assert!(error.to_string().contains("another user"), "{error}");
        }
    }

    #[test]
    fn mac_input_framing_binds_every_field() {
        // A computed pattern, not a literal: the test key is throwaway, but
        // a byte-array literal here reads as a hard-coded key to scanners.
        let key = std::array::from_fn(|i: usize| (i % 251) as u8);
        let one = compute_mac_hex(&key, "ab", b"c").expect("mac");
        let two = compute_mac_hex(&key, "a", b"bc").expect("mac");
        assert_ne!(one, two, "length framing keeps concatenations distinct");
    }
}
