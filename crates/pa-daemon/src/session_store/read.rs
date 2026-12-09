use super::view::is_warning_shown_row;
use super::{
    anyhow, fold_child_usage_attributions, fs, message_text, BufRead, Context, HashMap, Map, Path,
    PathBuf, Read, Result, SessionEntry, SessionFile, SessionHeader, SessionWindow,
    UsageRowSinkSlot, Value,
};

const CURRENT_SESSION_VERSION: u32 = 3;

fn new_session_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

#[must_use]
pub fn session_file_name(session_id: &str) -> String {
    format!("{session_id}.jsonl")
}

#[must_use]
pub fn parse_session_entries(content: &str) -> Vec<Value> {
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str(trimmed).ok()
        })
        .collect()
}

pub const SESSION_LIST_HEADER_READ_MAX_BYTES: usize = 512;

pub(crate) fn parse_session_header_line(line: &str) -> Option<SessionHeader> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    serde_json::from_value(value).ok()
}

pub(crate) fn read_first_line_bounded(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    read_first_line_bounded_from(&mut file, max_bytes)
}

pub(crate) fn read_first_line_bounded_from(
    file: &mut fs::File,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; max_bytes + 1];
    let mut filled = 0;
    while filled < buf.len() {
        let read = file.read(&mut buf[filled..]).ok()?;
        if read == 0 {
            return (filled > 0).then(|| strip_line_return(&buf[..filled]));
        }
        if let Some(at) = buf[filled..filled + read]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            if filled + at > max_bytes {
                return None;
            }
            return Some(strip_line_return(&buf[..filled + at]));
        }
        filled += read;
    }
    None
}

fn strip_line_return(line: &[u8]) -> Vec<u8> {
    let mut line = line.to_vec();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    line
}

#[must_use]
pub fn read_session_header_bounded(path: &Path) -> Option<SessionHeader> {
    let line = read_first_line_bounded(path, SESSION_LIST_HEADER_READ_MAX_BYTES)?;
    let text = std::str::from_utf8(&line).ok()?;
    parse_session_header_line(text)
}

#[must_use]
pub fn read_session_header(path: &Path) -> Option<SessionHeader> {
    let file = fs::File::open(path).ok()?;
    let mut first = String::new();
    std::io::BufReader::new(file).read_line(&mut first).ok()?;
    parse_session_header_line(&first)
}

#[must_use]
pub fn is_valid_session_file(path: &Path) -> bool {
    read_session_header_bounded(path).is_some()
}

impl SessionFile {
    /// # Errors
    pub fn open(path: &Path) -> Result<Self> {
        let file = fs::File::open(path)
            .with_context(|| format!("read session file {}", path.display()))?;
        let mut lines = std::io::BufReader::new(file).lines();
        let read_context = || format!("read session file {}", path.display());
        let mut first = None;
        for line in lines.by_ref() {
            let line = line.with_context(read_context)?;
            if !line.trim().is_empty() {
                first = Some(line);
                break;
            }
        }
        let first = first.ok_or_else(|| anyhow!("empty session file {}", path.display()))?;
        let header_value: Value = serde_json::from_str(first.trim())
            .with_context(|| format!("invalid session header in {}", path.display()))?;
        if header_value.get("type").and_then(Value::as_str) != Some("session") {
            return Err(anyhow!("missing session header in {}", path.display()));
        }
        let header: SessionHeader = serde_json::from_value(header_value)
            .with_context(|| format!("invalid session header in {}", path.display()))?;
        let mut file = SessionFile {
            path: path.to_path_buf(),
            header,
            entries: Vec::new(),
            by_id: HashMap::new(),
            chain: Vec::new(),
            leaf_id: None,
            branch_roles: Some(HashMap::new()),
            window: None,
            lease: None,
            trace_upload: None,
            anthropic_warning_shown: false,
            skipped_lines: 0,
            usage_row_sink: UsageRowSinkSlot::default(),
        };
        for line in lines {
            let line = line.with_context(read_context)?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionEntry>(trimmed) {
                Ok(entry) => file.push_index(entry),
                Err(_) => file.skipped_lines += 1,
            }
        }
        fold_child_usage_attributions(&mut file.entries);
        file.anthropic_warning_shown = file.branch().iter().copied().any(is_warning_shown_row);
        Ok(file)
    }

    /// # Errors
    pub fn open_windowed(path: &Path) -> Result<Self> {
        let Some(mut window) = pa_core::session::window::WindowedSessionStore::open(path)? else {
            return Self::open(path);
        };
        let header = window
            .entries()
            .iter()
            .find_map(|entry| match entry {
                pa_types::session::FileEntry::Header { header } => Some(header.clone()),
                _ => None,
            })
            .ok_or_else(|| anyhow!("window has no session header"))?;
        let anthropic_warning_shown = window.anthropic_warning_shown();
        let mut file = Self {
            path: path.to_owned(),
            header,
            entries: Vec::new(),
            by_id: HashMap::new(),
            chain: Vec::new(),
            leaf_id: None,
            branch_roles: None,
            window: None,
            lease: None,
            trace_upload: None,
            anthropic_warning_shown,
            skipped_lines: 0,
            usage_row_sink: UsageRowSinkSlot::default(),
        };
        let raw_count = window.raw_entries().len();
        for line in window
            .take_metadata_entries()
            .into_iter()
            .chain(window.take_raw_entries())
        {
            let Ok(entry) = serde_json::from_str(&line) else {
                return Self::open(path);
            };
            file.push_index(entry);
        }
        fold_child_usage_attributions(&mut file.entries);
        file.set_leaf(Some(window.leaf_id().to_owned()));
        let settings = window.settings();
        file.window = Some(SessionWindow {
            message_count: window.message_count(),
            first_message: window
                .first_user_message()
                .map(message_text)
                .filter(|text| !text.is_empty()),
            loaded_entries: file.entries.len(),
            compaction_count: window.compaction_count(),
            has_thinking_level: window.has_thinking_level(),
            has_service_tier: window.has_service_tier(),
            model: settings.model.clone(),
            boundary_model: window.boundary_model().cloned(),
            thinking_level: settings.thinking_level.clone(),
            service_tier: settings.service_tier,
            retained_ids: file.entries[file.entries.len() - raw_count..]
                .iter()
                .map(|entry| entry.id.clone())
                .collect(),
            older_path_stats: window.older_path_stats().clone(),
        });
        Ok(file)
    }

    #[cfg(test)]
    pub(super) fn ensure_full_history(&mut self) -> Result<()> {
        if self.window.is_some() {
            let full = Self::open(&self.path)?;
            self.install_full_history(full);
        }
        Ok(())
    }

    pub(crate) fn install_full_history(&mut self, mut full: Self) {
        let Some(window) = &self.window else {
            return;
        };
        for entry in &self.entries[window.loaded_entries..] {
            if !full.by_id.contains_key(&entry.id) {
                full.push_index(entry.clone());
            }
        }
        full.set_leaf(self.leaf_id.clone());
        // Same leaf, same branch: the window's counts already hold the unloaded prefix.
        full.branch_roles = self.branch_roles.take();
        full.lease.clone_from(&self.lease);
        full.trace_upload.clone_from(&self.trace_upload);
        full.usage_row_sink.clone_from(&self.usage_row_sink);
        // The merged store's leaf is the window's leaf: re-derive the gate
        // from the merged ACTIVE branch — the full open's own-leaf answer
        // can disagree, a post-snapshot marker must hydrate, and an
        // off-path one must not (the full scan never wins here).
        full.anthropic_warning_shown = full.branch().iter().copied().any(is_warning_shown_row);
        *self = full;
    }

    /// Create a new in-memory session; persisted with the first flush.
    pub fn create(cwd: &str, parent_session: Option<&str>, rlm_depth: u32) -> Self {
        let header = SessionHeader {
            version: Some(CURRENT_SESSION_VERSION),
            id: new_session_id(),
            timestamp: crate::util::now_iso(),
            cwd: cwd.to_string(),
            parent_session: parent_session.map(str::to_string),
            rlm_depth: Some(u64::from(rlm_depth)),
            git: None,
            rest: Map::default(),
        };
        SessionFile {
            path: PathBuf::new(),
            header,
            entries: Vec::new(),
            by_id: HashMap::new(),
            chain: Vec::new(),
            leaf_id: None,
            branch_roles: Some(HashMap::new()),
            window: None,
            lease: None,
            trace_upload: None,
            anthropic_warning_shown: false,
            skipped_lines: 0,
            usage_row_sink: UsageRowSinkSlot::default(),
        }
    }
}
