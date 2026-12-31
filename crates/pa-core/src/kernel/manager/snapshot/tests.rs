use super::*;
use crate::kernel::snapshot_mac;

/// The payload cap the manager-side fixtures sign and verify under.
const TEST_PAYLOAD_CAP: u64 = 1024 * 1024;

fn committed_payload(
    dir: &std::path::Path,
    session_id: &str,
    payload: &[u8],
) -> std::path::PathBuf {
    let payload_path = dir.join("kernel-state.dill");
    std::fs::write(&payload_path, payload).expect("write payload");
    let key_path = dir.join("mac.key");
    snapshot_mac::write_snapshot_mac(&key_path, session_id, &payload_path, TEST_PAYLOAD_CAP)
        .expect("write mac");
    payload_path
}

#[test]
fn a_post_authentication_path_swap_cannot_change_the_restored_bytes() {
    let dir = tempfile::tempdir().expect("temp dir");
    let key_path = dir.path().join("mac.key");
    let payload_path = committed_payload(dir.path(), "session-a", b"authenticated bytes");
    // Authentication reads and verifies the payload once...
    let verified = snapshot_mac::authenticate_snapshot(
        &key_path,
        "session-a",
        &payload_path,
        TEST_PAYLOAD_CAP,
    )
    .expect("a locally captured snapshot passes verification");
    // ...and the original path is then swapped and removed out from
    // under the restore.
    std::fs::write(&payload_path, b"attacker bytes").expect("swap payload");
    std::fs::remove_file(&payload_path).expect("remove payload");
    // Only the staged copy reaches the kernel, and it holds exactly the
    // authenticated bytes.
    let staged = stage_verified_snapshot(&verified).expect("stage verified bytes");
    assert_eq!(
        std::fs::read(staged.payload_path()).expect("read staged payload"),
        b"authenticated bytes",
        "the kernel must unpickle the authenticated bytes, not the swapped path's"
    );
}

#[cfg(unix)]
#[test]
fn the_staged_snapshot_is_owner_only_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;
    let staged = stage_verified_snapshot(b"payload bytes").expect("stage");
    let dir = staged.dir.clone();
    let payload_path = staged.payload_path();
    assert_eq!(
        std::fs::metadata(&dir)
            .expect("staged dir")
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "the staging directory must be owner-only"
    );
    assert_eq!(
        std::fs::metadata(&payload_path)
            .expect("staged payload")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "the staged payload must be owner-only"
    );
    drop(staged);
    assert!(!payload_path.exists(), "drop must remove the staged file");
    assert!(!dir.exists(), "drop must remove the staging directory");
}

#[test]
fn a_staging_failure_removes_the_staging_directory() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path().join("prime-agent-kernel-restore-collided");
    std::fs::create_dir(&dir).expect("pre-created staging directory");
    std::fs::write(dir.join("kernel-state.dill"), b"leftover").expect("leftover payload");
    // The exclusive payload create refuses the leftover file — the same
    // class of in-directory failure as a full or unusable staging area —
    // and the cleanup guard must remove the whole staging directory.
    let error = stage_verified_snapshot_at(dir.clone(), b"payload bytes")
        .expect_err("the exclusive create refuses the leftover payload");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists,
        "the failure is the exclusive create: {error}"
    );
    assert!(
        !dir.exists(),
        "a failed stage must remove the staging directory, not leak it"
    );
}

#[test]
fn a_crashed_empty_staging_directory_is_reused() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path().join("prime-agent-kernel-restore-orphan");
    std::fs::create_dir(&dir).expect("crash orphan directory");
    let staged = stage_verified_snapshot_at(dir.clone(), b"payload bytes")
        .expect("an empty orphan directory self-heals");
    assert_eq!(
        std::fs::read(staged.payload_path()).expect("staged payload"),
        b"payload bytes"
    );
    drop(staged);
    assert!(!dir.exists());
}
