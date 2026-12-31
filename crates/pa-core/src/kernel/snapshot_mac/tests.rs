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
    write_snapshot_mac(&key_path, session_id, &payload_path, TEST_PAYLOAD_CAP).expect("write mac");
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
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).expect("chmod key");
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
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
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
    let missing =
        authenticate_snapshot_if_present(Some(&key_path), "session-a", &absent, TEST_PAYLOAD_CAP)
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
