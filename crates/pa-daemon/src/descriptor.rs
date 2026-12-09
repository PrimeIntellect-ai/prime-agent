use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use pa_types::daemon::{DaemonWorkerDescriptor, DaemonWorkerLifecycle, DurableDaemonCreateCommand};

pub const SUPERVISOR_CONFIG_FILE_NAME: &str = "supervisor-config";

pub type WorkerLifecycle = DaemonWorkerLifecycle;
pub type WorkerDescriptor = DaemonWorkerDescriptor;

pub fn durable_create_command(payload: &Value) -> DurableDaemonCreateCommand {
    let mut rest = serde_json::Map::new();
    if let Some(object) = payload.as_object() {
        for (key, value) in object {
            if key == "type" || key == "sessionPath" || key == "noSession" {
                continue;
            }
            rest.insert(key.clone(), value.clone());
        }
    }
    DurableDaemonCreateCommand {
        session_path: payload
            .get("sessionPath")
            .and_then(Value::as_str)
            .map(str::to_string),
        no_session: payload.get("noSession").and_then(Value::as_bool),
        rest,
    }
}

pub fn worker_launch_env(
    agent_dir: &Path,
    supervisor_socket: &str,
    instance_id: &str,
    descriptor: &DaemonWorkerDescriptor,
) -> std::collections::BTreeMap<String, String> {
    let cwd = descriptor
        .create_command
        .rest
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    let script = descriptor
        .create_command
        .rest
        .get("script")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut env = std::collections::BTreeMap::from([
        (crate::worker::WORKER_ROLE_ENV.to_string(), "1".to_string()),
        (
            crate::worker::WORKER_TOKEN_ENV.to_string(),
            descriptor.authentication_token.clone(),
        ),
        (
            crate::worker::WORKER_INSTANCE_ID_ENV.to_string(),
            instance_id.to_string(),
        ),
        (
            crate::worker::WORKER_ACTIVE_SESSION_ID_ENV.to_string(),
            descriptor.root_active_session_id.clone(),
        ),
        (
            crate::lease::SESSION_LEASE_OWNER_ID_ENV.to_string(),
            descriptor.root_active_session_id.clone(),
        ),
        (
            crate::worker::WORKER_SUPERVISOR_SOCKET_ENV.to_string(),
            supervisor_socket.to_string(),
        ),
        (
            crate::worker::WORKER_SOCKET_ENV.to_string(),
            descriptor.socket_path.clone(),
        ),
        (
            crate::worker::WORKER_RECOVERY_JOURNAL_ENV.to_string(),
            descriptor.recovery_journal_path.clone(),
        ),
        (crate::worker::WORKER_CWD_ENV.to_string(), cwd),
        (
            crate::paths::AGENT_DIR_ENV.to_string(),
            agent_dir.to_string_lossy().to_string(),
        ),
    ]);
    if let Some(script) = script {
        env.insert(crate::worker::WORKER_SCRIPT_ENV.to_string(), script);
    }
    if descriptor
        .create_command
        .rest
        .get("decisionChild")
        .and_then(Value::as_bool)
        == Some(true)
    {
        env.insert(
            crate::worker::WORKER_DECISION_CHILD_ENV.to_string(),
            "1".to_string(),
        );
    }
    if let Some(orphan_journal_path) = &descriptor.orphan_process_journal_path {
        env.insert(
            pa_core::kernel::orphan_journal::ORPHAN_PROCESS_JOURNAL_ENV.to_string(),
            orphan_journal_path.clone(),
        );
    }
    if let Some(dir) = &descriptor.session_dir {
        env.insert(crate::paths::SESSION_DIR_ENV.to_string(), dir.clone());
    }
    if descriptor.telemetry_disabled == Some(true) {
        env.insert(
            crate::worker::WORKER_TELEMETRY_DISABLED_ENV.to_string(),
            "1".to_string(),
        );
    }
    env
}

/// # Panics
#[must_use]
pub fn create_command_payload(durable: &DurableDaemonCreateCommand) -> Value {
    let mut payload = json!({ "type": "create" });
    let object = payload.as_object_mut().expect("object literal");
    if let Some(session_path) = &durable.session_path {
        object.insert("sessionPath".into(), json!(session_path));
    }
    if let Some(no_session) = durable.no_session {
        object.insert("noSession".into(), json!(no_session));
    }
    for (key, value) in &durable.rest {
        object.insert(key.clone(), value.clone());
    }
    payload
}

/// # Errors
pub fn validate_descriptor(
    descriptor: &WorkerDescriptor,
    supervisor_socket_path: &Path,
) -> Result<()> {
    {
        if descriptor.version != 2 {
            return Err(anyhow!(
                "unsupported worker descriptor version {}",
                descriptor.version
            ));
        }
        if normalize_path(&descriptor.supervisor_socket_path)
            != normalize_path(&supervisor_socket_path.to_string_lossy())
        {
            return Err(anyhow!(
                "worker descriptor belongs to another supervisor socket"
            ));
        }
        if descriptor.worker_id.is_empty()
            || descriptor.pid == 0
            || descriptor.socket_path.is_empty()
            || descriptor.authentication_token.is_empty()
            || descriptor.root_active_session_id.is_empty()
        {
            return Err(anyhow!("worker descriptor is missing required fields"));
        }
        Ok(())
    }
}

#[must_use]
pub fn descriptor_lifecycle_str(descriptor: &WorkerDescriptor) -> String {
    serde_json::to_value(descriptor.lifecycle)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "starting".to_string())
}

fn normalize_path(value: &str) -> String {
    std::path::Path::new(value)
        .to_string_lossy()
        .trim_end_matches('/')
        .to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedSupervisorConfig {
    pub version: u32,
    pub socket_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_session_dir: Option<String>,
}

#[must_use]
pub fn descriptor_dir(agent_dir: &Path, socket_path: &Path) -> PathBuf {
    agent_dir
        .join("daemon-workers")
        .join(crate::paths::hash_key(&socket_path.to_string_lossy(), 12))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum TempSync {
    Synced,
    Unsynced,
}

/// # Errors
pub fn write_file_atomic(path: &Path, content: &str) -> Result<()> {
    write_file_atomic_at(path, content, TempSync::Synced)
}

/// # Errors
pub(crate) fn write_file_atomic_unsynced(path: &Path, content: &str) -> Result<()> {
    write_file_atomic_at(path, content, TempSync::Unsynced)
}

fn write_file_atomic_at(path: &Path, content: &str, sync: TempSync) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let file =
            std::fs::File::create(&temp).with_context(|| format!("create {}", temp.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writer.write_all(content.as_bytes())?;
        writer.flush()?;
        if matches!(sync, TempSync::Synced) {
            writer.get_ref().sync_all()?;
        }
    }
    let _ = pa_core::platform::perms::restrict_file(&temp);
    pa_core::platform::rename_onto(&temp, path)
        .with_context(|| format!("persist {}", path.display()))?;
    #[cfg(test)]
    atomic_write_probe::record(path, sync);
    Ok(())
}

#[cfg(test)]
pub(crate) mod atomic_write_probe {
    use super::{PathBuf, TempSync};
    use std::sync::Mutex;

    static RECORDED: Mutex<Vec<(PathBuf, TempSync)>> = Mutex::new(Vec::new());

    pub(crate) fn record(path: &std::path::Path, sync: TempSync) {
        RECORDED
            .lock()
            .expect("atomic write probe")
            .push((path.to_path_buf(), sync));
    }

    pub(crate) fn take_under(root: &std::path::Path) -> Vec<(PathBuf, TempSync)> {
        let mut recorded = RECORDED.lock().expect("atomic write probe");
        let (under, rest): (Vec<_>, Vec<_>) = recorded
            .drain(..)
            .partition(|(path, _)| path.starts_with(root));
        *recorded = rest;
        under
    }
}

/// # Errors
pub fn persist_worker(path: &Path, descriptor: &WorkerDescriptor) -> Result<()> {
    persist_worker_at(path, descriptor, TempSync::Synced)
}

/// # Errors
pub(crate) fn persist_worker_at(
    path: &Path,
    descriptor: &WorkerDescriptor,
    sync: TempSync,
) -> Result<()> {
    let mut descriptor = descriptor.clone();
    descriptor.updated_at = crate::util::now_iso();
    let content = serde_json::to_string_pretty(&descriptor)?;
    write_file_atomic_at(path, &content, sync)
}

pub(crate) fn identity_pending_path(descriptor_path: &Path) -> PathBuf {
    descriptor_path.with_extension("identity-pending")
}

/// # Errors
pub(crate) fn write_identity_pending(
    descriptor_path: &Path,
    session_id: &str,
    session_file: &str,
    moved_at: &str,
) -> Result<()> {
    let record = serde_json::json!({
        "sessionId": session_id,
        "sessionFile": session_file,
        "movedAt": moved_at,
    });
    write_file_atomic(
        &identity_pending_path(descriptor_path),
        &serde_json::to_string(&record)?,
    )
}

#[must_use]
pub(crate) fn read_identity_pending(descriptor_path: &Path) -> Option<(String, String, String)> {
    let content = std::fs::read_to_string(identity_pending_path(descriptor_path)).ok()?;
    let record: serde_json::Value = serde_json::from_str(&content).ok()?;
    let session_id = record.get("sessionId").and_then(Value::as_str)?;
    let session_file = record.get("sessionFile").and_then(Value::as_str)?;
    let moved_at = record.get("movedAt").and_then(Value::as_str)?;
    Some((
        session_id.to_string(),
        session_file.to_string(),
        moved_at.to_string(),
    ))
}

/// # Errors
pub(crate) fn clear_identity_pending(descriptor_path: &Path) -> Result<()> {
    match std::fs::remove_file(identity_pending_path(descriptor_path)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow!("remove the identity-pending record: {error}")),
    }
}

#[must_use]
pub fn load_descriptors(
    dir: &Path,
    supervisor_socket_path: &Path,
) -> Vec<(PathBuf, WorkerDescriptor)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut loaded = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(SUPERVISOR_CONFIG_FILE_NAME) {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut descriptor) = serde_json::from_str::<WorkerDescriptor>(&content) else {
            continue;
        };
        if validate_descriptor(&descriptor, supervisor_socket_path).is_err() {
            continue;
        }
        backfill_orphan_journal_path(dir, &mut descriptor);
        loaded.push((path, descriptor));
    }
    loaded
}

pub fn backfill_orphan_journal_path(dir: &Path, descriptor: &mut WorkerDescriptor) {
    if descriptor.orphan_process_journal_path.is_none() {
        descriptor.orphan_process_journal_path = Some(
            crate::journal::orphan_journal_path(dir, &descriptor.worker_id)
                .to_string_lossy()
                .to_string(),
        );
    }
}

#[must_use]
pub fn load_supervisor_config(
    path: &Path,
    socket_path: &Path,
) -> Option<PersistedSupervisorConfig> {
    let content = std::fs::read_to_string(path).ok()?;
    let config: PersistedSupervisorConfig = serde_json::from_str(&content).ok()?;
    if config.version != 1
        || normalize_path(&config.socket_path) != normalize_path(&socket_path.to_string_lossy())
    {
        return None;
    }
    Some(config)
}

/// # Errors
pub fn persist_supervisor_config(path: &Path, config: &PersistedSupervisorConfig) -> Result<()> {
    write_file_atomic_unsynced(path, &serde_json::to_string_pretty(config)?)
}

use std::io::Write as _;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    #[test]
    fn write_file_atomic_replaces_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("descriptor.json");
        std::fs::write(&path, "stale").unwrap();
        write_file_atomic(&path, "next").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "next");
        assert!(
            std::fs::read_dir(dir.path()).unwrap().count() == 1,
            "the temp file must not survive the rename"
        );
    }

    #[test]
    fn unsynced_atomic_write_replaces_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("supervisor.config.json");
        std::fs::write(&path, "stale").unwrap();
        write_file_atomic_unsynced(&path, "next").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "next");
        assert!(
            std::fs::read_dir(dir.path()).unwrap().count() == 1,
            "the temp file must not survive the unsynced rename"
        );
    }

    #[test]
    fn persist_worker_at_unsynced_stamps_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.json");
        let descriptor: WorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "wspawn",
            "pid": 4242,
            "socketPath": "/tmp/w.sock",
            "recoveryJournalPath": "/tmp/w.recovery.jsonl",
            "supervisorSocketPath": "/tmp/d.sock",
            "authenticationToken": "tok",
            "rootActiveSessionId": "wspawn",
            "createdAt": "2026-10-01T00:00:00Z",
            "updatedAt": "2026-10-01T00:00:00Z",
            "lifecycle": "starting",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        persist_worker_at(&path, &descriptor, TempSync::Unsynced).expect("persist");
        let persisted: WorkerDescriptor =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parse");
        assert_eq!(persisted.worker_id, "wspawn");
        assert_eq!(persisted.pid, 4242);
        assert_eq!(persisted.lifecycle, WorkerLifecycle::Starting);
        assert_ne!(
            persisted.updated_at, descriptor.updated_at,
            "the fresh updated_at stamp rides the spawn record"
        );
        assert!(
            std::fs::read_dir(dir.path()).unwrap().count() == 1,
            "the temp file must not survive the rename"
        );
    }

    #[test]
    fn persisted_supervisor_config_round_trips_through_the_unsynced_write() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("d.sock");
        let path = dir.path().join("supervisor.config.json");
        let default_session_dir = dir.path().join("sessions");
        persist_supervisor_config(
            &path,
            &PersistedSupervisorConfig {
                version: 1,
                socket_path: socket.to_string_lossy().to_string(),
                default_session_dir: Some(default_session_dir.to_string_lossy().to_string()),
            },
        )
        .unwrap();
        let loaded =
            load_supervisor_config(&path, &socket).expect("the unsynced persist stays parseable");
        assert_eq!(
            (
                loaded.version,
                loaded.socket_path,
                loaded.default_session_dir
            ),
            (
                1,
                socket.to_string_lossy().to_string(),
                Some(default_session_dir.to_string_lossy().to_string())
            ),
            "the loaded config matches the unsynced write and belongs to its socket"
        );
    }

    #[test]
    fn durable_create_round_trips() {
        let payload = json!({
            "type": "create",
            "sessionPath": "/a.jsonl",
            "cwd": "/tmp",
            "name": "faux",
            "script": "/script.json",
        });
        let durable = durable_create_command(&payload);
        assert_eq!(durable.session_path.as_deref(), Some("/a.jsonl"));
        let rebuilt = create_command_payload(&durable);
        assert_eq!(rebuilt["type"], "create");
        assert_eq!(rebuilt["sessionPath"], "/a.jsonl");
        assert_eq!(rebuilt["cwd"], "/tmp");
        assert_eq!(rebuilt["name"], "faux");
        assert_eq!(rebuilt["script"], "/script.json");
    }

    #[test]
    fn descriptor_validates_against_socket() {
        let descriptor = WorkerDescriptor {
            version: 2,
            worker_id: "abc123def456".to_string(),
            pid: 42,
            process_start_id: None,
            socket_path: "/tmp/w.sock".to_string(),
            recovery_journal_path: "/tmp/w.recovery.jsonl".to_string(),
            orphan_process_journal_path: None,
            supervisor_socket_path: "/tmp/daemon.sock".to_string(),
            authentication_token: "tok".to_string(),
            worker_instance_id: Some("inst".to_string()),
            root_active_session_id: "abc123def456".to_string(),
            owner_client_id: None,
            root_session_id: None,
            session_file: Some("/a.jsonl".to_string()),
            session_dir: None,
            telemetry_disabled: None,
            created_at: "t".to_string(),
            updated_at: "t".to_string(),
            lifecycle: WorkerLifecycle::Ready,
            create_command: DurableDaemonCreateCommand {
                session_path: Some("/a.jsonl".to_string()),
                no_session: None,
                rest: Map::default(),
            },
            consecutive_failures: 0,
            stop_requested_at: None,
            archive_on_stop: None,
            last_failure_at: None,
            last_error: None,
            rest: Map::default(),
        };
        let json = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(json["lifecycle"], "ready");
        assert_eq!(json["workerId"], "abc123def456");
        validate_descriptor(&descriptor, Path::new("/tmp/daemon.sock")).expect("valid");
        assert!(validate_descriptor(&descriptor, Path::new("/tmp/other.sock")).is_err());
    }
}
