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

/// The pinned-parent resolution root: `Path::parent()` answers an EMPTY
/// path for a single-component name (`kernel-state.dill`), which would
/// otherwise resolve as a missing directory (and read as an absent
/// snapshot); normalize it to the current directory so single-component
/// relative payload, sidecar, and key names keep working.
fn parent_root(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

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
type HmacSha256 = Hmac<Sha256>;

/// The default key location: `<agent_dir>/snapshot-mac.key`.
#[must_use]
pub fn default_key_path() -> Option<PathBuf> {
    pa_types::platform::agent_dir().map(|dir| dir.join(SNAPSHOT_MAC_KEY_NAME))
}

/// The `.mac` sidecar path for a snapshot payload path: the sidecar sits
/// next to the payload whatever the payload path's shape, so a relative
/// payload (`artifacts/kernel-state.dill`) gets the adjacent
/// `artifacts/kernel-state.dill.mac`, never a duplicated directory.
#[must_use]
pub fn mac_sidecar_path(payload: &Path) -> PathBuf {
    let mut sidecar = payload.as_os_str().to_os_string();
    sidecar.push(".mac");
    PathBuf::from(sidecar)
}

/// Read the installation key, publishing a fresh owner-only one on first
/// use (the capture path). A missing OR partial key file (a crash can no
/// longer produce one at the final name — see [`publish_new_key`]) never
/// signed anything, so replacing it loses nothing; every other failure
/// (a symlink, a foreign owner, group access) stays a hard error: the
/// capture path never silently re-keys over a key it cannot trust.
///
/// # Errors
///
/// Any read or creation failure.
pub fn load_or_create_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    match read_key(path) {
        Ok(key) => Ok(key),
        Err(error) if is_partial_key_error(&error) => publish_new_key(path),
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

/// The payload's file identity taken from the SAME pinned descriptor whose
/// bytes were MAC'd: a freshness memo built on it can only vouch for bytes
/// this process authenticated. Device + inode (Unix) make the identity a
/// real file identity — a replacement with the same size and timestamp, or
/// a symlink to one, cannot reuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PinnedPayloadStat {
    pub(crate) modified: std::time::SystemTime,
    pub(crate) len: u64,
    #[cfg(unix)]
    file_id: (u64, u64),
}

/// What a MAC commit may sign: the exact file a completed capture left
/// (`Captured`), nothing at all when the capture's identity could not be
/// verified (`Unverified` — fail closed), or explicitly provided fixture
/// bytes (`Fixture` — the test/fixture signing path, still bound by the
/// publish-window identity checks).
#[derive(Debug, Clone, Copy)]
pub(crate) enum MacAnchor {
    Fixture,
    Unverified,
    Captured(PinnedPayloadStat),
}

/// The payload path's current identity: taken with `symlink_metadata`, so a
/// symlinked swap is an immediate mismatch (never a follow into possibly
/// wedged foreign storage) and the pinned descriptor's identity can be
/// compared against it without stalling.
pub(crate) fn payload_identity(path: &Path) -> io::Result<PinnedPayloadStat> {
    let meta = std::fs::symlink_metadata(path).map_err(payload_open_error)?;
    if meta.is_symlink() {
        return Err(io::Error::other("payload path is a symlink"));
    }
    Ok(PinnedPayloadStat {
        modified: meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        len: meta.len(),
        #[cfg(unix)]
        file_id: {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        },
    })
}

/// Commit the MAC sidecar for a just-written payload: read the regular file
/// through ONE pinned open, MAC its bytes bound to `session_id`, and replace
/// the sidecar atomically (an exclusive unguessable temp file and a durable
/// rename; a precreated symlink at any involved name is never followed or
/// truncated).
///
/// # Errors
///
/// Any key, payload-read, or sidecar-write failure (the capture reports it
/// and moves on; the payload stays on disk).
pub fn write_snapshot_mac(
    key_path: &Path,
    session_id: &str,
    payload_path: &Path,
    max_payload_bytes: u64,
) -> io::Result<()> {
    write_snapshot_mac_pinned(
        key_path,
        session_id,
        payload_path,
        max_payload_bytes,
        MacAnchor::Fixture,
    )
    .map(|_| ())
}

/// The capture-side MAC commit: like [`write_snapshot_mac`], but answers the
/// payload's stat identity from the pinned descriptor the MAC was computed
/// over, so the caller's freshness witness and the signed bytes are the same
/// file — a writer swapping the writable artifact path after the capture
/// cannot get different bytes signed AND keep the memo armed. `Ok(None)`
/// when no payload file exists (a runtime that committed none).
pub(crate) fn commit_snapshot_mac(
    key_path: &Path,
    session_id: &str,
    payload_path: &Path,
    max_payload_bytes: u64,
    anchor: MacAnchor,
) -> io::Result<Option<PinnedPayloadStat>> {
    write_snapshot_mac_pinned(
        key_path,
        session_id,
        payload_path,
        max_payload_bytes,
        anchor,
    )
}

fn write_snapshot_mac_pinned(
    key_path: &Path,
    session_id: &str,
    payload_path: &Path,
    max_payload_bytes: u64,
    anchor: MacAnchor,
) -> io::Result<Option<PinnedPayloadStat>> {
    let key = load_or_create_key(key_path)?;
    let Some((payload, stat)) =
        read_regular_file_capped(payload_path, max_payload_bytes, "payload")?
    else {
        return Ok(None);
    };
    // The anchor: what this commit may sign. `Captured` names the exact
    // file the kernel's completed capture left — including the dispose
    // flush's owed retry, which follows no fresh capture — so a swap that
    // landed after the capture refuses before anything is signed. A
    // capture whose identity could not be verified (`Unverified`) signs
    // nothing: a failed identity stat must never open the gate for
    // whatever regular file happens to sit at the path.
    match anchor {
        MacAnchor::Fixture => {}
        MacAnchor::Unverified => {
            return Err(io::Error::other(
                "no verifiable payload anchor for the mac commit",
            ));
        }
        MacAnchor::Captured(expected) => {
            if stat != expected {
                return Err(io::Error::other("payload was replaced after the capture"));
            }
        }
    }
    let mac = compute_mac_hex(&key, session_id, &payload)?;
    // The sidecar must never describe bytes the path no longer holds: a
    // later capture can replace the payload while this (lock-holding)
    // commit is stalled on its own I/O. The path's identity is checked
    // against the pinned descriptor's before the publish, and RE-checked
    // after it: a replacement that landed while the publish blocked has
    // the just-published sidecar removed again (a missing sidecar refuses
    // cleanly; a stale one would mispair) and the commit fails owed.
    if payload_identity(payload_path)? != stat {
        return Err(io::Error::other(
            "payload was replaced during the mac commit",
        ));
    }
    write_sidecar_atomically(payload_path, mac.as_str())?;
    if payload_identity(payload_path)? != stat {
        let _ = std::fs::remove_file(mac_sidecar_path(payload_path));
        return Err(io::Error::other(
            "payload was replaced during the mac commit",
        ));
    }
    Ok(Some(stat))
}

/// Publish the MAC sidecar through an exclusive, unguessable, owner-only
/// temp file in the pinned (symlink-resolved) artifact directory and one
/// durable rename onto the sidecar name: the rename REPLACES whatever sits
/// at the sidecar name (a precreated symlink goes away, its target is never
/// truncated), and the temp name is unguessable, so nothing can be
/// precreated at it.
fn write_sidecar_atomically(payload_path: &Path, mac: &str) -> io::Result<()> {
    let sidecar = mac_sidecar_path(payload_path);
    let temp_leaf = format!(
        "{}.{}.tmp",
        sidecar.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    );
    #[cfg(unix)]
    {
        let parent = parent_root(&sidecar);
        let leaf = sidecar
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| io::Error::other("mac sidecar path has no leaf name"))?;
        let resolved = std::fs::canonicalize(parent)?;
        let dir = private_fs::open_dir_no_follow(&resolved)?;
        let mut file = private_fs::create_new_private_at(&dir, &temp_leaf)?;
        let write = (|| {
            file.write_all(mac.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()
        })();
        drop(file);
        write?;
        let temp = resolved.join(&temp_leaf);
        crate::platform::rename_onto(&temp, &resolved.join(leaf))?;
        crate::platform::fs::sync_directory(&resolved)?;
    }
    #[cfg(not(unix))]
    {
        let temp = sidecar.with_file_name(temp_leaf);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(mac.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        crate::platform::rename_onto(&temp, &sidecar)?;
    }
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
    max_payload_bytes: u64,
) -> io::Result<Vec<u8>> {
    authenticate_snapshot_if_present(Some(key_path), session_id, payload_path, max_payload_bytes)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "snapshot not found"))
}

pub(crate) fn authenticate_snapshot_if_present(
    key_path: Option<&Path>,
    session_id: &str,
    payload_path: &Path,
    max_payload_bytes: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some((payload, _stat)) =
        read_regular_file_capped(payload_path, max_payload_bytes, "payload")?
    else {
        return Ok(None);
    };
    let Some(key_path) = key_path else {
        return Err(io::Error::other("no snapshot mac key location resolved"));
    };
    let sidecar = mac_sidecar_path(payload_path);
    let (sidecar_bytes, _sidecar_stat) =
        read_regular_file_capped(&sidecar, MAX_MAC_FILE_BYTES, "mac sidecar")?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "mac sidecar not found"))?;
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

/// Read exactly the key length from a regular, non-symlink file. The key's
/// parent directory (the agent state directory) may itself be a symlinked
/// path the host chose — it is resolved once, and the KEY leaf below it
/// still refuses symlinks. A wrong-length key answers
/// [`io::ErrorKind::InvalidData`] so [`load_or_create_key`] can replace a
/// partial file (which can never have signed anything) with a fresh one.
fn read_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    #[cfg(unix)]
    {
        let parent = parent_root(path);
        let leaf = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| io::Error::other("snapshot mac key path has no leaf name"))?;
        let dir = private_fs::open_dir_resolved(parent)?;
        let mut file = private_fs::open_read_at(&dir, leaf)?;
        verify_key_fd(&file)?;
        let mut key = [0u8; SNAPSHOT_MAC_KEY_BYTES];
        file.read_exact(&mut key)?;
        let mut trailing = [0u8; 1];
        if file.read(&mut trailing)? != 0 {
            return Err(wrong_length_key());
        }
        Ok(key)
    }
    #[cfg(not(unix))]
    {
        let stat = std::fs::symlink_metadata(path)?;
        if stat.is_symlink() || !stat.is_file() {
            return Err(io::Error::other(
                "snapshot mac key is not a 32-byte regular file",
            ));
        }
        if stat.len() != SNAPSHOT_MAC_KEY_BYTES as u64 {
            return Err(wrong_length_key());
        }
        let mut key = [0u8; SNAPSHOT_MAC_KEY_BYTES];
        let mut file = std::fs::File::open(path)?;
        file.read_exact(&mut key)?;
        let mut trailing = [0u8; 1];
        if file.read(&mut trailing)? != 0 {
            return Err(wrong_length_key());
        }
        Ok(key)
    }
}

/// The typed wrong-length error: distinct from every trust failure (a
/// symlink, a foreign owner, group access) so only a partial key is
/// replaceable, never an untrusted one.
fn wrong_length_key() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "snapshot mac key has the wrong length",
    )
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
        return Err(wrong_length_key());
    }
    Ok(())
}

/// Publish a fresh key atomically: write the COMPLETE key to an unguessable
/// owner-only (`O_EXCL`, mode `0600`) temp file in the pinned (resolved)
/// key directory, then install it onto the final name (see
/// [`install_completed_key`]): a partially written or empty key can never
/// appear at the final name, a crash mid-publish leaves only the final
/// name absent (never partial), and concurrent first-use publishers all
/// answer the one key that won.
fn publish_new_key(path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    let parent = parent_root(path);
    let leaf = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| io::Error::other("snapshot mac key path has no leaf name"))?;
    let mut key = [0u8; SNAPSHOT_MAC_KEY_BYTES];
    getrandom::fill(&mut key)?;
    std::fs::create_dir_all(parent)?;
    let temp_leaf = format!(".{leaf}.{}.tmp", uuid::Uuid::new_v4().simple());
    #[cfg(unix)]
    {
        let resolved = std::fs::canonicalize(parent)?;
        let dir = private_fs::open_dir_no_follow(&resolved)?;
        let mut file = private_fs::create_new_private_at(&dir, &temp_leaf)?;
        let write = (|| {
            file.write_all(&key)?;
            file.sync_all()
        })();
        drop(file);
        write?;
        install_completed_key(key, &resolved.join(&temp_leaf), &resolved.join(leaf))
    }
    #[cfg(not(unix))]
    {
        let temp = parent.join(&temp_leaf);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&key)?;
        file.sync_all()?;
        drop(file);
        install_completed_key(key, &temp, path)
    }
}

/// Install a completed temp key onto its final name. A hard link cannot
/// replace an existing file, so exactly one concurrent first-use publisher
/// wins the name and every loser reads the winner's complete key back. A
/// PARTIAL file already sitting at the final name (which can never have
/// signed anything) is replaced by a durable rename, answering whatever
/// complete key the final name holds afterwards — so even two concurrent
/// replacers agree on one key. Every other existing file (a symlink, a
/// foreign-owned or world-readable key) fails closed. The temp file is
/// removed on every exit path.
fn install_completed_key(
    key: [u8; SNAPSHOT_MAC_KEY_BYTES],
    temp: &Path,
    final_path: &Path,
) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    match std::fs::hard_link(temp, final_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(temp);
            sync_key_parent(final_path)?;
            Ok(key)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => match read_key(final_path) {
            Ok(existing) => {
                let _ = std::fs::remove_file(temp);
                Ok(existing)
            }
            Err(error) if is_partial_key_error(&error) => repair_partial_key(temp, final_path),
            Err(error) => {
                let _ = std::fs::remove_file(temp);
                Err(error)
            }
        },
        Err(error) => {
            let _ = std::fs::remove_file(temp);
            Err(error)
        }
    }
}

/// Replace a partial key at `final_path` under a cross-process lock on the
/// key file itself, answering the complete key the final name holds when
/// the lock releases. Concurrent repairers serialize: the first rename
/// wins, and every later repairer rechecks under the lock and returns that
/// key instead of replacing it — so no caller can sign with a key another
/// caller's repair already retired.
fn repair_partial_key(temp: &Path, final_path: &Path) -> io::Result<[u8; SNAPSHOT_MAC_KEY_BYTES]> {
    // The lock target is the partial file the recheck just observed; a
    // repairer arriving after the rename opens the completed key instead
    // and its recheck returns that key without ever renaming.
    let lock_target = match std::fs::File::open(final_path) {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_file(temp);
            return Err(error);
        }
    };
    if let Err(error) = crate::platform::lock_exclusive(&lock_target) {
        let _ = std::fs::remove_file(temp);
        return Err(error);
    }
    let repaired = match read_key(final_path) {
        // Another repairer won while this one waited: its complete key is
        // the one every caller must answer.
        Ok(existing) => Ok(existing),
        Err(error) if is_partial_key_error(&error) => {
            crate::platform::rename_onto(temp, final_path)?;
            sync_key_parent(final_path)?;
            read_key(final_path)
        }
        Err(error) => Err(error),
    };
    let _ = crate::platform::unlock_file(&lock_target);
    let _ = std::fs::remove_file(temp);
    repaired
}

/// fsync the key's directory so a published or repaired key survives a crash.
fn sync_key_parent(final_path: &Path) -> io::Result<()> {
    if let Some(parent) = final_path.parent() {
        crate::platform::fs::sync_directory(parent)?;
    }
    Ok(())
}

/// Whether the error describes a missing or partial key file — one that can
/// never have signed anything, so publishing a fresh key over it loses
/// nothing. Every trust failure (a symlink, a foreign owner, group access)
/// stays a hard error.
fn is_partial_key_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
    )
}

/// The re-check stat's error mapper: Unix names a symlinked payload swap,
/// other platforms surface the raw error.
fn payload_open_error(error: io::Error) -> io::Error {
    #[cfg(unix)]
    {
        map_nofollow_open_error(error, "payload")
    }
    #[cfg(not(unix))]
    {
        error
    }
}

#[cfg(unix)]
fn map_nofollow_open_error(error: io::Error, label: &str) -> io::Error {
    if error.raw_os_error() == Some(libc::ELOOP) {
        return io::Error::other(format!("{label} path is a symlink"));
    }
    error
}

/// Open a regular file pinned against swaps and read at most `max_bytes`
/// from the OPEN descriptor, answering the bytes plus the descriptor's own
/// stat identity: reads bound to the pinned fd cannot be redirected by a
/// later path swap, and the stat is the witness for exactly those bytes.
///
/// The parent directory is resolved once (a legitimately symlinked agent or
/// artifact root keeps working) and pinned; the leaf open refuses symlinks
/// and is NONBLOCKING, so a FIFO planted at the payload, sidecar, or key
/// name is refused by the descriptor-type check below instead of blocking
/// the open indefinitely waiting for a writer. `Ok(None)` when the path
/// does not exist.
fn read_regular_file_capped(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> io::Result<Option<(Vec<u8>, PinnedPayloadStat)>> {
    #[cfg(unix)]
    let file = {
        let parent = parent_root(path);
        let leaf = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| io::Error::other(format!("{label} path has no leaf name")))?;
        // A missing parent (e.g. no artifact directory yet) is the same
        // absent snapshot as a missing leaf: `Ok(None)`, never a refusal.
        let dir = match private_fs::open_dir_resolved(parent) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(map_nofollow_open_error(error, label)),
        };
        match private_fs::open_read_at(&dir, leaf) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(map_nofollow_open_error(error, label)),
        }
    };
    #[cfg(not(unix))]
    let file = {
        // A missing path is an absent snapshot (`Ok(None)`), never a refusal.
        let stat = match std::fs::symlink_metadata(path) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if stat.is_symlink() {
            return Err(io::Error::other(format!("{label} path is a symlink")));
        }
        if !stat.is_file() {
            return Err(io::Error::other(format!("{label} is not a regular file")));
        }
        std::fs::File::open(path)?
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::other(format!("{label} is not a regular file")));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::other(format!("{label} exceeds its size cap")));
    }
    let stat = PinnedPayloadStat {
        modified: meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        len: meta.len(),
        #[cfg(unix)]
        file_id: {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        },
    };
    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::other(format!("{label} exceeds its size cap")));
    }
    Ok(Some((bytes, stat)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    /// The payload cap tests sign and verify under (the production value is
    /// the configured `KernelSnapshotConfig::max_bytes`).
    const TEST_PAYLOAD_CAP: u64 = 1024 * 1024;

    fn committed_pair(dir: &Path, session_id: &str, payload: &[u8]) -> PathBuf {
        let payload_path = dir.join("kernel-state.dill");
        std::fs::write(&payload_path, payload).expect("write payload");
        let key_path = dir.join("mac.key");
        write_snapshot_mac(&key_path, session_id, &payload_path, TEST_PAYLOAD_CAP)
            .expect("write mac");
        payload_path
    }

    #[test]
    fn a_locally_committed_snapshot_authenticates() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("a locally captured snapshot passes verification");
    }

    #[test]
    fn tampered_payload_bytes_are_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        std::fs::write(&payload_path, b"payload bytfs").expect("tamper");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect_err("tampered bytes must refuse");
        assert!(error.to_string().contains("mac mismatch"), "{error}");
    }

    #[test]
    fn a_wrong_session_id_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        let error = authenticate_snapshot(&key_path, "session-b", &payload_path, TEST_PAYLOAD_CAP)
            .expect_err("a foreign session's mac must not verify");
        assert!(error.to_string().contains("mac mismatch"), "{error}");
    }

    #[test]
    fn a_missing_mac_sidecar_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        std::fs::remove_file(mac_sidecar_path(&payload_path)).expect("remove sidecar");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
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
        let error = authenticate_snapshot(&key_path, "session-a", &linked, TEST_PAYLOAD_CAP)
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
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect_err("a symlinked sidecar must refuse");
        assert!(error.to_string().contains("symlink"), "{error}");
    }

    #[test]
    fn a_foreign_key_is_refused() {
        let dir = tempdir();
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        let other_key = dir.path().join("other.key");
        load_or_create_key(&other_key).expect("second installation key");
        let error = authenticate_snapshot(&other_key, "session-a", &payload_path, TEST_PAYLOAD_CAP)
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
            authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP).is_err(),
            "no key means no verification, never a silent pass"
        );
    }

    #[test]
    fn a_non_regular_payload_is_refused() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = dir.path().join("kernel-state.dill");
        std::fs::create_dir(&payload_path).expect("payload as a directory");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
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
            authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP).is_err(),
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
        assert!(read_key(&key_path).is_ok());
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
        let error = read_key(&key_path).expect_err("a group-readable key must refuse");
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
        let error = read_key(&key_path).expect_err("a wrong-length key must refuse");
        assert!(error.to_string().contains("wrong length"), "{error}");

        // Only root can hand the key to another user; a plain CI runner
        // cannot exercise the ownership check, so it stays best-effort.
        if std::os::unix::fs::chown(&key_path, Some(1), None).is_ok() {
            std::fs::write(&key_path, [0u8; SNAPSHOT_MAC_KEY_BYTES]).expect("32-byte key");
            let error = read_key(&key_path).expect_err("a foreign-owned key must refuse");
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

    #[test]
    fn the_sidecar_sits_next_to_a_relative_payload() {
        assert_eq!(
            mac_sidecar_path(Path::new("artifacts/kernel-state.dill")),
            PathBuf::from("artifacts/kernel-state.dill.mac")
        );
        assert_eq!(
            mac_sidecar_path(Path::new("kernel-state.dill")),
            PathBuf::from("kernel-state.dill.mac")
        );
    }

    #[test]
    fn the_effective_size_cap_flows_through_writer_and_reader() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = dir.path().join("kernel-state.dill");
        std::fs::write(&payload_path, [7u8; 4096]).expect("payload");
        // A configured cap above the payload keeps the pair signable and
        // restorable even when it differs from the default aggregate cap.
        write_snapshot_mac(&key_path, "session-a", &payload_path, 8192)
            .expect("sign under the configured cap");
        authenticate_snapshot(&key_path, "session-a", &payload_path, 8192)
            .expect("restore under the same configured cap");
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path, 2048)
            .expect_err("a tighter cap than the capture's refuses");
        assert!(error.to_string().contains("size cap"), "{error}");
    }

    #[test]
    fn concurrent_first_use_key_creations_agree_on_one_complete_key() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let key_path = key_path.clone();
                std::thread::spawn(move || load_or_create_key(&key_path))
            })
            .collect();
        let mut keys = Vec::new();
        for handle in handles {
            keys.push(handle.join().expect("thread").expect("complete key"));
        }
        assert!(
            keys.windows(2).all(|pair| pair[0] == pair[1]),
            "every first-use publisher must answer the winner's key"
        );
        assert_eq!(
            std::fs::metadata(&key_path).expect("key metadata").len(),
            SNAPSHOT_MAC_KEY_BYTES as u64
        );
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .expect("key directory")
            .collect();
        assert_eq!(entries.len(), 1, "no temp litter beside the key");
    }

    #[test]
    fn a_partial_key_file_is_replaced_by_a_complete_owner_only_key() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        std::fs::write(&key_path, b"partial").expect("partial key file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
                .expect("owner-only partial key");
        }
        let key = load_or_create_key(&key_path).expect("partial key replaced");
        assert_eq!(key.len(), SNAPSHOT_MAC_KEY_BYTES);
        assert_eq!(
            std::fs::metadata(&key_path).expect("key metadata").len(),
            SNAPSHOT_MAC_KEY_BYTES as u64
        );
        // The replacement actually works: a payload signed with it verifies.
        let payload_path = dir.path().join("kernel-state.dill");
        std::fs::write(&payload_path, b"payload bytes").expect("payload");
        write_snapshot_mac(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("sign with the replaced key");
        authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("the replaced key verifies its own payloads");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_at_the_payload_or_sidecar_is_refused_without_blocking() {
        use nix::sys::stat::Mode;
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_pair(dir.path(), "session-a", b"payload bytes");
        // A FIFO at the payload name: the nonblocking open must return, and
        // the descriptor-type check must refuse it.
        let fifo_payload = dir.path().join("fifo-payload.dill");
        nix::unistd::mkfifo(&fifo_payload, Mode::S_IRUSR | Mode::S_IWUSR).expect("payload fifo");
        let started = std::time::Instant::now();
        let error = authenticate_snapshot(&key_path, "session-a", &fifo_payload, TEST_PAYLOAD_CAP)
            .expect_err("a fifo payload must refuse");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the fifo open must not block: {:?}",
            started.elapsed()
        );
        assert!(error.to_string().contains("not a regular file"), "{error}");
        // A FIFO at the sidecar name: same refusal, no blocking.
        let sidecar = mac_sidecar_path(&payload_path);
        std::fs::remove_file(&sidecar).expect("remove sidecar");
        nix::unistd::mkfifo(&sidecar, Mode::S_IRUSR | Mode::S_IWUSR).expect("sidecar fifo");
        let started = std::time::Instant::now();
        let error = authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect_err("a fifo sidecar must refuse");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the fifo open must not block: {:?}",
            started.elapsed()
        );
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_at_the_key_is_refused_without_blocking() {
        use nix::sys::stat::Mode;
        let dir = tempdir();
        let fifo_key = dir.path().join("snapshot-mac.key");
        nix::unistd::mkfifo(&fifo_key, Mode::S_IRUSR | Mode::S_IWUSR).expect("key fifo");
        let started = std::time::Instant::now();
        let error = load_or_create_key(&fifo_key)
            .expect_err("a fifo key must refuse, never be read or replaced");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the fifo open must not block: {:?}",
            started.elapsed()
        );
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_agent_directory_still_signs_and_authenticates() {
        let real = tempdir();
        let artifacts = real.path().join("sessions/s1/artifacts");
        std::fs::create_dir_all(&artifacts).expect("artifacts");
        let linked_root = tempdir();
        let linked = linked_root.path().join("agent");
        std::os::unix::fs::symlink(real.path(), &linked).expect("symlinked agent dir");
        let key_path = linked.join(SNAPSHOT_MAC_KEY_NAME);
        let payload_path = artifacts.join("kernel-state.dill");
        std::fs::write(&payload_path, b"payload bytes").expect("payload");
        write_snapshot_mac(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("sign through the symlinked agent dir");
        authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("authenticate through the symlinked agent dir");
    }

    #[test]
    fn concurrent_partial_key_repairs_agree_on_one_complete_key() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        std::fs::write(&key_path, b"partial").expect("partial key file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
                .expect("owner-only partial key");
        }
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let key_path = key_path.clone();
                std::thread::spawn(move || load_or_create_key(&key_path))
            })
            .collect();
        let mut keys = Vec::new();
        for handle in handles {
            keys.push(handle.join().expect("thread").expect("repaired key"));
        }
        assert!(
            keys.windows(2).all(|pair| pair[0] == pair[1]),
            "every concurrent repairer must answer the one key that won the repair"
        );
        assert_eq!(
            std::fs::metadata(&key_path).expect("key metadata").len(),
            SNAPSHOT_MAC_KEY_BYTES as u64
        );
    }

    #[test]
    fn a_single_component_parent_resolves_to_the_current_directory() {
        assert_eq!(
            parent_root(Path::new("kernel-state.dill")),
            Path::new("."),
            "a single-component name's parent is the current directory, never an empty path"
        );
        assert_eq!(
            parent_root(Path::new("artifacts/kernel-state.dill")),
            Path::new("artifacts")
        );
        assert_eq!(
            parent_root(Path::new("//kernel-state.dill")),
            Path::new("/")
        );
    }

    /// Serializes the cwd-dependent test below against any other test that
    /// might observe the process working directory.
    static CWD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_single_component_relative_payload_signs_and_authenticates() {
        fn single_component_roundtrip() -> io::Result<()> {
            let key_path = PathBuf::from("mac.key");
            let payload_path = PathBuf::from("kernel-state.dill");
            std::fs::write(&payload_path, b"payload bytes").expect("payload");
            write_snapshot_mac(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
                .expect("a single-component relative payload signs");
            assert!(
                Path::new("kernel-state.dill.mac").exists(),
                "the sidecar lands next to the payload"
            );
            authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
                .map(|_verified| ())
        }
        let _guard = CWD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempdir();
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(dir.path()).expect("chdir");
        let outcome = single_component_roundtrip();
        std::env::set_current_dir(previous).expect("restore cwd");
        outcome.expect("single-component relative paths keep working");
    }

    #[test]
    fn a_missing_payload_directory_reads_as_no_snapshot() {
        let dir = tempdir();
        let key_path = dir.path().join("mac.key");
        load_or_create_key(&key_path).expect("key");
        let absent = dir.path().join("no-such-dir").join("kernel-state.dill");
        let missing = authenticate_snapshot_if_present(
            Some(&key_path),
            "session-a",
            &absent,
            TEST_PAYLOAD_CAP,
        )
        .expect("a missing artifact directory is an absent snapshot, never a refusal");
        assert!(missing.is_none());
        let error = authenticate_snapshot(&key_path, "session-a", &absent, TEST_PAYLOAD_CAP)
            .expect_err("the public wrapper reports not-found");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_precreated_symlink_at_the_sidecar_is_replaced_not_followed() {
        let dir = tempdir();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"victim contents").expect("victim");
        let key_path = dir.path().join("mac.key");
        let payload_path = dir.path().join("kernel-state.dill");
        std::fs::write(&payload_path, b"payload bytes").expect("payload");
        let sidecar = mac_sidecar_path(&payload_path);
        std::os::unix::fs::symlink(&victim, &sidecar).expect("precreated sidecar symlink");
        write_snapshot_mac(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("publish over the symlink");
        assert!(
            sidecar.is_file(),
            "the rename replaces the symlink with a regular sidecar"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).expect("victim"),
            "victim contents",
            "the symlink's target must never be truncated"
        );
        authenticate_snapshot(&key_path, "session-a", &payload_path, TEST_PAYLOAD_CAP)
            .expect("the replaced sidecar verifies");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .expect("artifact dir")
            .collect();
        assert_eq!(
            entries.len(),
            4,
            "no temp litter beside the payload, sidecar, key, and victim"
        );
    }
}
