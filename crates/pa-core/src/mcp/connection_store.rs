use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::settings::storage::{atomic_write_with, AtomicWriteOptions};

const FILE_VERSION: u8 = 1;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectionRecord {
    pub connection_id: String,
    pub service_id: String,
    pub endpoint: String,
    pub label: String,
    pub status: McpConnectionStatus,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(rename = "attemptId", default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpConnectionStatus {
    Connected,
    Pending,
    Error,
}

impl McpConnectionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            McpConnectionStatus::Connected => "connected",
            McpConnectionStatus::Pending => "pending",
            McpConnectionStatus::Error => "error",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionsFile {
    version: u8,
    #[serde(default)]
    connections: HashMap<String, McpConnectionRecord>,
}

#[derive(Debug)]
pub struct McpConnectionStore {
    path: PathBuf,
    records: HashMap<String, McpConnectionRecord>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

fn record_valid(record: &McpConnectionRecord) -> bool {
    !record.connection_id.is_empty()
        && !record.service_id.is_empty()
        && !record.endpoint.is_empty()
        && !record.label.is_empty()
        && record.created_at > 0
        && record.updated_at > 0
}

impl McpConnectionStore {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let mut store = Self {
            path: path.into(),
            records: HashMap::new(),
        };
        store.load();
        store
    }

    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            records: HashMap::new(),
        }
    }

    pub fn load(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        self.records = read_records(&self.path);
    }

    pub fn records(&self) -> Vec<McpConnectionRecord> {
        let mut records: Vec<McpConnectionRecord> = self.records.values().cloned().collect();
        records.sort_by(|a, b| a.connection_id.cmp(&b.connection_id));
        records
    }

    pub fn get(&self, connection_id: &str) -> Option<&McpConnectionRecord> {
        self.records.get(connection_id)
    }

    #[cfg(test)]
    pub(crate) fn upsert(&mut self, record: &McpConnectionRecord) -> Result<(), anyhow::Error> {
        self.with_disk_state(|records| {
            records.insert(record.connection_id.clone(), record.clone());
        })
    }

    pub(crate) fn upsert_if(
        &mut self,
        record: &McpConnectionRecord,
        should_commit: impl FnOnce() -> bool,
    ) -> Result<bool, anyhow::Error> {
        if self.path.as_os_str().is_empty() {
            if !should_commit() {
                return Ok(false);
            }
            self.records
                .insert(record.connection_id.clone(), record.clone());
            return Ok(true);
        }
        let lock = crate::platform::lock_dir::LockDir::acquire(
            &self.path,
            std::time::Duration::from_secs(10),
        )
        .map_err(|error| anyhow::anyhow!("connection store lock: {error}"))?;
        if !should_commit() {
            drop(lock);
            return Ok(false);
        }
        let mut records = read_records(&self.path);
        records.insert(record.connection_id.clone(), record.clone());
        write_records(&self.path, &records)?;
        drop(lock);
        self.records = records;
        Ok(true)
    }

    pub fn remove(&mut self, connection_id: &str) -> Result<(), anyhow::Error> {
        self.with_disk_state(|records| {
            records.remove(connection_id);
        })
    }

    pub fn apply_verify_result(
        &mut self,
        record: &McpConnectionRecord,
        still_current: bool,
    ) -> Result<bool, anyhow::Error> {
        let connection_id = record.connection_id.clone();
        let mut committed = false;
        self.with_disk_state(|records| match records.get(&connection_id) {
            None if still_current => {
                records.insert(connection_id.clone(), record.clone());
                committed = true;
            }
            Some(existing) if existing.attempt_id.is_none() && still_current => {
                records.insert(connection_id.clone(), record.clone());
                committed = true;
            }
            _ => {}
        })?;
        Ok(committed)
    }

    fn with_disk_state(
        &mut self,
        change: impl FnOnce(&mut HashMap<String, McpConnectionRecord>),
    ) -> Result<(), anyhow::Error> {
        if self.path.as_os_str().is_empty() {
            change(&mut self.records);
            return Ok(());
        }
        let lock = crate::platform::lock_dir::LockDir::acquire(
            &self.path,
            std::time::Duration::from_secs(10),
        )
        .map_err(|error| anyhow::anyhow!("connection store lock: {error}"))?;
        let mut records = read_records(&self.path);
        change(&mut records);
        write_records(&self.path, &records)?;
        drop(lock);
        self.records = records;
        Ok(())
    }
}

fn read_records(path: &Path) -> HashMap<String, McpConnectionRecord> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(file) = serde_json::from_str::<ConnectionsFile>(&content) else {
        return HashMap::new();
    };
    if file.version != FILE_VERSION {
        return HashMap::new();
    }
    let mut records = HashMap::new();
    for (id, record) in file.connections {
        if id == record.connection_id && record_valid(&record) {
            records.insert(id, record);
        }
    }
    records
}

fn write_records(
    path: &Path,
    records: &HashMap<String, McpConnectionRecord>,
) -> Result<(), anyhow::Error> {
    let ordered: std::collections::BTreeMap<&String, &McpConnectionRecord> =
        records.iter().collect();
    let doc = serde_json::json!({
        "version": FILE_VERSION,
        "connections": ordered,
    });
    atomic_write_with(
        path,
        &serde_json::to_string_pretty(&doc)?,
        AtomicWriteOptions { fsync: true },
    )?;
    Ok(())
}

pub fn new_pending_record(
    connection_id: &str,
    service_id: &str,
    label: &str,
    endpoint: &str,
) -> McpConnectionRecord {
    let now = now_ms();
    McpConnectionRecord {
        connection_id: connection_id.to_string(),
        service_id: service_id.to_string(),
        endpoint: endpoint.to_string(),
        label: label.to_string(),
        status: McpConnectionStatus::Pending,
        created_at: now,
        updated_at: now,
        verified_at: None,
        tool_count: None,
        last_error: None,
        attempt_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_write_takes_exactly_one_fsync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let record = McpConnectionRecord {
            connection_id: "c1".to_string(),
            service_id: "acme".to_string(),
            endpoint: "https://acme.example/mcp".to_string(),
            label: "Acme".to_string(),
            status: McpConnectionStatus::Connected,
            created_at: 1,
            updated_at: 1,
            verified_at: Some(2),
            tool_count: Some(3),
            last_error: None,
            attempt_id: None,
        };
        let mut records = HashMap::new();
        records.insert(record.connection_id.clone(), record);
        let doc = serde_json::json!({
            "version": FILE_VERSION,
            "connections": records.iter().collect::<std::collections::BTreeMap<&String, &McpConnectionRecord>>(),
        });
        let expected = serde_json::to_string_pretty(&doc).unwrap();
        let before = crate::settings::storage::opt_in_fsync_calls();
        write_records(&path, &records).unwrap();
        assert_eq!(
            crate::settings::storage::opt_in_fsync_calls(),
            before + 1,
            "the registry write must flush the temp file before the rename"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }
}
