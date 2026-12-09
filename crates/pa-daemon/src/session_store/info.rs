use super::{
    fs, info_sidecar, list_sessions, normalize_state_status, Cow, Deserialize, HashMap, Path,
    PathBuf, Serialize, SessionHeader, Usage, Value,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub state: Option<String>,
    pub model: Option<(String, String)>,
    pub thinking_level: Option<String>,
    pub parent_session_path: Option<String>,
    pub rlm_depth: u32,
    pub created: String,
    pub modified: String,
    pub message_count: usize,
    pub first_message: String,
    /// The own-usage summary; `None` when the session recorded no billable work.
    pub usage: Option<crate::session_usage::SessionUsageSummary>,
    /// How many rows carry usage: the usage ledger's cheap completeness check.
    pub usage_rows: u64,
}

/// The scan's read-buffer size: one 64 KiB fill reads the typical session in
/// a single syscall; only the syscall chunking changes.
const SESSION_SCAN_READ_BUF_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SessionInfoGeneration {
    pub(super) len: u64,
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) mtime: i64,
    pub(super) mtime_ns: i64,
    pub(super) ctime: i64,
    pub(super) ctime_ns: i64,
}

impl SessionInfoGeneration {
    #[cfg(unix)]
    pub(super) fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_ns: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_ns: meta.ctime_nsec(),
        }
    }

    #[cfg(not(unix))]
    pub(super) fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            dev: 0,
            ino: 0,
            mtime: 0,
            mtime_ns: 0,
            ctime: 0,
            ctime_ns: 0,
        }
    }
}

const SESSION_SCAN_MAX_RETAINED_USAGE_ENTRIES: usize = 400_000;

pub(super) const SESSION_SCAN_MAX_CACHED_STATES: usize = 4096;

#[derive(Default)]
pub(super) struct SessionInfoScanCache {
    pub(super) states: HashMap<PathBuf, SessionScanState>,
    pub(super) order: std::collections::BTreeMap<u64, PathBuf>,
    pub(super) ordinal_by_path: HashMap<PathBuf, u64>,
    pub(super) next_ordinal: u64,
    retained_usage_entries: usize,
}

impl SessionInfoScanCache {
    pub(super) fn drop_state(&mut self, path: &Path) {
        if let Some(state) = self.states.remove(path) {
            self.retained_usage_entries -= state.accounted_usage_entries;
        }
        if let Some(ordinal) = self.ordinal_by_path.remove(path) {
            self.order.remove(&ordinal);
        }
    }

    fn mark_recent(&mut self, path: &Path) {
        if let Some(ordinal) = self.ordinal_by_path.remove(path) {
            self.order.remove(&ordinal);
        }
        if self.next_ordinal == u64::MAX {
            let ordered: Vec<PathBuf> = self.order.values().cloned().collect();
            self.order.clear();
            self.ordinal_by_path.clear();
            for (ordinal, old_path) in ordered.into_iter().enumerate() {
                let ordinal = ordinal as u64;
                self.ordinal_by_path.insert(old_path.clone(), ordinal);
                self.order.insert(ordinal, old_path);
            }
            self.next_ordinal = self.order.len() as u64;
        }
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        self.ordinal_by_path.insert(path.to_path_buf(), ordinal);
        self.order.insert(ordinal, path.to_path_buf());
    }

    pub(super) fn touch(&mut self, path: &Path) {
        if self.states.contains_key(path) {
            self.mark_recent(path);
        }
    }

    pub(super) fn store_state(&mut self, path: &Path, state: SessionScanState) {
        self.drop_state(path);
        let mut state = state;
        state.accounted_usage_entries = state.acc.usage_scan.retained_entries();
        self.retained_usage_entries += state.accounted_usage_entries;
        self.states.insert(path.to_path_buf(), state);
        self.mark_recent(path);
        while self.retained_usage_entries > SESSION_SCAN_MAX_RETAINED_USAGE_ENTRIES
            || self.states.len() > SESSION_SCAN_MAX_CACHED_STATES
        {
            let Some((_, front)) = self.order.first_key_value() else {
                break;
            };
            let front = front.clone();
            self.drop_state(&front);
        }
    }
}

pub(super) fn session_info_cache() -> &'static std::sync::Mutex<SessionInfoScanCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<SessionInfoScanCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(SessionInfoScanCache::default()))
}

pub(super) const SESSION_SCAN_RESUME_TAIL_BYTES: usize = 16;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct SessionScanAccumulator {
    header: Option<SessionHeader>,
    name: Option<String>,
    state: Option<String>,
    model: Option<(String, String)>,
    thinking_level: Option<String>,
    pub(super) message_count: usize,
    pub(super) first_message: String,
    last_activity_ms: Option<u64>,
    usage_scan: crate::session_usage::UsageScan,
}

#[derive(Serialize, Deserialize)]
pub(super) struct SessionScanState {
    generation: SessionInfoGeneration,
    pub(super) acc: SessionScanAccumulator,
    offset: u64,
    pub(super) tail: [u8; SESSION_SCAN_RESUME_TAIL_BYTES],
    #[serde(skip)]
    info: Option<SessionInfo>,
    #[serde(skip)]
    accounted_usage_entries: usize,
}

impl SessionScanState {
    pub(super) fn fresh(generation: SessionInfoGeneration) -> Self {
        Self {
            generation,
            acc: SessionScanAccumulator::default(),
            offset: 0,
            tail: [b'\n'; SESSION_SCAN_RESUME_TAIL_BYTES],
            info: None,
            accounted_usage_entries: 0,
        }
    }

    pub(super) fn clone_for_resume(&self) -> Self {
        Self {
            generation: self.generation,
            acc: SessionScanAccumulator {
                header: self.acc.header.clone(),
                name: self.acc.name.clone(),
                state: self.acc.state.clone(),
                model: self.acc.model.clone(),
                thinking_level: self.acc.thinking_level.clone(),
                message_count: self.acc.message_count,
                first_message: self.acc.first_message.clone(),
                last_activity_ms: self.acc.last_activity_ms,
                usage_scan: self.acc.usage_scan.clone(),
            },
            offset: self.offset,
            tail: self.tail,
            info: None,
            accounted_usage_entries: 0,
        }
    }

    #[cfg_attr(not(unix), allow(clippy::unused_self))]
    fn same_file_identity(
        &self,
        #[cfg_attr(not(unix), allow(unused_variables))] generation: &SessionInfoGeneration,
    ) -> bool {
        #[cfg(unix)]
        {
            self.generation.dev == generation.dev && self.generation.ino == generation.ino
        }
        #[cfg(not(unix))]
        {
            let _ = generation;
            false
        }
    }

    pub(super) fn advance_tail(&mut self, line: &[u8]) {
        let keep = SESSION_SCAN_RESUME_TAIL_BYTES - 1;
        if line.len() >= keep {
            self.tail[..keep].copy_from_slice(&line[line.len() - keep..]);
            self.tail[keep] = b'\n';
        } else {
            let shift = line.len() + 1;
            self.tail.copy_within(shift.., 0);
            let at = SESSION_SCAN_RESUME_TAIL_BYTES - shift;
            self.tail[at..keep].copy_from_slice(line);
            self.tail[keep] = b'\n';
        }
    }

    fn prefix_intact(&self, file: &fs::File) -> bool {
        use std::io::{Read, Seek, SeekFrom};
        if self.offset == 0 {
            return true;
        }
        let window = SESSION_SCAN_RESUME_TAIL_BYTES as u64;
        let start = self.offset.saturating_sub(window);
        let len = (self.offset - start) as usize;
        let mut read_back = vec![0u8; len];
        let mut cursor = file;
        if cursor.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        if cursor.read_exact(&mut read_back).is_err() {
            return false;
        }
        read_back.as_slice() == &self.tail[self.tail.len() - len..]
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionInfoMessage<'a> {
    #[serde(default, borrow)]
    pub(super) role: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) provider: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) model: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) timestamp: Option<&'a serde_json::value::RawValue>,
    #[serde(default)]
    usage: Option<crate::session_usage::ScanUsage>,
    #[serde(default, borrow)]
    pub(super) content: Option<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionInfoEntry<'a> {
    #[serde(borrow, rename = "type")]
    pub(super) type_: Cow<'a, str>,
    #[serde(borrow, rename = "id")]
    pub(super) id: Cow<'a, str>,
    #[serde(borrow, rename = "timestamp")]
    pub(super) _timestamp: Cow<'a, str>,
    #[serde(borrow, default, rename = "parentId")]
    pub(super) _parent_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(super) name: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) state: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) provider: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) model_id: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) thinking_level: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    pub(super) message: Option<SessionInfoMessage<'a>>,
    #[serde(borrow, default)]
    pub(super) target_id: Option<Cow<'a, str>>,
    #[serde(default)]
    child_usage: Option<crate::session_usage::ScanUsage>,
    #[serde(default)]
    aggregate_usage: Option<crate::session_usage::ScanUsage>,
}

#[must_use]
pub fn read_session_info(path: &Path) -> Option<SessionInfo> {
    let mut file = fs::File::open(path).ok()?;
    read_session_info_from(&mut file, path).map(|(info, _)| info)
}

pub(crate) fn read_session_info_from(
    file: &mut fs::File,
    path: &Path,
) -> Option<(SessionInfo, bool)> {
    let generation = SessionInfoGeneration::from_metadata(&file.metadata().ok()?);

    let state = {
        let mut cache = session_info_cache().lock().ok()?;
        match cache.states.get(path) {
            Some(cached) if cached.generation == generation => {
                let info = cached.info.clone();
                cache.touch(path);
                return info.map(|info| (info, false));
            }
            Some(cached)
                if cached.same_file_identity(&generation)
                    && generation.len > cached.generation.len =>
            {
                if cached.prefix_intact(file) {
                    Some(cached.clone_for_resume())
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let (mut state, sidecar_behind) = match state {
        Some(state) => (state, false),
        None => match info_sidecar::load(path) {
            Some(cached) if cached.generation == generation => (cached, false),
            Some(cached)
                if cached.same_file_identity(&generation)
                    && generation.len > cached.generation.len
                    && cached.prefix_intact(file) =>
            {
                (cached, true)
            }
            _ => (SessionScanState::fresh(generation), true),
        },
    };
    if std::io::Seek::seek(file, std::io::SeekFrom::Start(state.offset)).is_err() {
        return None;
    }
    let torn_tail = {
        let mut reader = std::io::BufReader::with_capacity(SESSION_SCAN_READ_BUF_BYTES, &mut *file);
        state.scan_from_cursor(&mut reader, generation.len)?
    };
    let stats_mtime_ms = || {
        file.metadata().ok().and_then(|meta| {
            meta.modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as u64)
        })
    };
    let info = state.build_info(path, stats_mtime_ms, Some(&torn_tail))?;
    let modified_ms = state.acc.last_activity_ms.unwrap_or(0);
    if cfg!(unix)
        && modified_ms > 0
        && file
            .metadata()
            .is_ok_and(|meta| SessionInfoGeneration::from_metadata(&meta) == generation)
        && fs::metadata(path)
            .is_ok_and(|meta| SessionInfoGeneration::from_metadata(&meta) == generation)
    {
        state.generation = generation;
        state.info = Some(info.clone());
        if let Ok(mut cache) = session_info_cache().lock() {
            cache.store_state(path, state);
        }
    }
    Some((info, sidecar_behind))
}

impl SessionScanState {
    fn scan_from_cursor(
        &mut self,
        reader: &mut std::io::BufReader<&mut fs::File>,
        size: u64,
    ) -> Option<String> {
        let mut line = String::new();
        loop {
            line.clear();
            let consumed = std::io::BufRead::read_line(reader, &mut line).ok()?;
            if consumed == 0 {
                break;
            }
            let complete = line.ends_with('\n');
            if !complete && (self.offset + consumed as u64) >= size {
                return Some(line);
            }
            if complete {
                line.pop();
            }
            fold_scan_entry(&mut self.acc, &line)?;
            self.offset += consumed as u64;
            self.advance_tail(line.as_bytes());
            if !complete {
                break;
            }
        }
        Some(String::new())
    }

    pub(super) fn build_info(
        &self,
        path: &Path,
        stats_mtime_ms: impl FnOnce() -> Option<u64>,
        torn: Option<&str>,
    ) -> Option<SessionInfo> {
        let snapshot;
        let acc = match torn.filter(|tail| !tail.trim().is_empty()) {
            Some(tail) => {
                let mut snap = self.acc.clone();
                fold_scan_entry(&mut snap, tail)?;
                snapshot = snap;
                &snapshot
            }
            None => &self.acc,
        };
        let usage = acc.usage_scan.summary();
        let usage_rows = acc.usage_scan.usage_rows();
        let header = acc.header.as_ref()?;
        let modified_ms = acc
            .last_activity_ms
            .filter(|ms| *ms > 0)
            .or_else(|| crate::util::iso_to_unix_ms(&header.timestamp))
            .or_else(stats_mtime_ms);
        let modified = modified_ms
            .map(crate::util::iso_from_unix_ms)
            .unwrap_or_default();
        Some(SessionInfo {
            path: path.to_path_buf(),
            id: header.id.clone(),
            cwd: header.cwd.clone(),
            name: acc.name.clone(),
            state: acc.state.clone(),
            model: acc.model.clone(),
            thinking_level: acc.thinking_level.clone(),
            parent_session_path: header.parent_session.clone(),
            rlm_depth: header.rlm_depth.unwrap_or(0) as u32,
            created: header.timestamp.clone(),
            modified,
            message_count: acc.message_count,
            first_message: if acc.first_message.is_empty() {
                "(no messages)".to_string()
            } else {
                acc.first_message.clone()
            },
            usage,
            usage_rows,
        })
    }
}

/// The text fold of one message's `content` from the borrowed raw span
/// (parsing it back yields the identical `Value`, no second whole-line walk).
/// `None` content and an unparsable span both read as empty text.
pub(super) fn message_content_text(content: Option<&serde_json::value::RawValue>) -> String {
    content
        .map(|raw| {
            crate::types::content_to_text(
                &serde_json::from_str::<Value>(raw.get()).unwrap_or_default(),
            )
        })
        .unwrap_or_default()
}

pub(super) fn raw_string(raw: Option<&serde_json::value::RawValue>) -> Option<Cow<'_, str>> {
    serde_json::from_str(raw?.get()).ok()
}

pub(super) fn raw_u64(raw: Option<&serde_json::value::RawValue>) -> Option<u64> {
    serde_json::from_str(raw?.get()).ok()
}

pub(super) fn fold_scan_entry(acc: &mut SessionScanAccumulator, raw: &str) -> Option<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(());
    }
    let Ok(entry) = serde_json::from_str::<SessionInfoEntry>(trimmed) else {
        return Some(());
    };
    match entry.type_.as_ref() {
        "session" => {
            let parsed: SessionHeader = serde_json::from_str(trimmed).ok()?;
            acc.header = Some(parsed);
        }
        "session_info" => {
            acc.name = raw_string(entry.name)
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string);
        }
        "session_state" => {
            if let Some(status) = entry
                .state
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                .as_ref()
                .and_then(|s| s.get("status"))
                .and_then(Value::as_str)
            {
                acc.state = Some(normalize_state_status(status));
            }
        }
        "model_change" => {
            acc.model = Some((
                raw_string(entry.provider)?.into_owned(),
                raw_string(entry.model_id)?.into_owned(),
            ));
        }
        "thinking_level_change" => {
            if let Some(level) = raw_string(entry.thinking_level)
                .as_deref()
                .map(str::trim)
                .filter(|level| !level.is_empty())
            {
                acc.thinking_level = Some(level.to_string());
            }
        }
        "child_usage_attributed" => {
            acc.usage_scan.fold_child_attribution(
                &entry.id,
                entry.target_id.as_deref(),
                entry.child_usage.map(Usage::from),
                entry.aggregate_usage.map(Usage::from),
            );
        }
        "message" => {
            acc.message_count += 1;
            if let Some(message) = entry.message {
                let role = raw_string(message.role);
                let role = role.as_deref();
                acc.usage_scan
                    .fold_message(&entry.id, role, message.usage.map(Usage::from));
                if role == Some("assistant") {
                    if let (Some(provider), Some(model_id)) =
                        (raw_string(message.provider), raw_string(message.model))
                    {
                        acc.model = Some((provider.to_string(), model_id.to_string()));
                    }
                }
                if matches!(role, Some("user" | "assistant")) {
                    if let Some(timestamp) = raw_u64(message.timestamp) {
                        acc.last_activity_ms =
                            Some(acc.last_activity_ms.unwrap_or(0).max(timestamp));
                    }
                }
                if role == Some("user") && acc.first_message.is_empty() {
                    let text = message_content_text(message.content);
                    if !text.is_empty() {
                        acc.first_message.clone_from(&text);
                    }
                }
            }
        }
        type_ => acc
            .usage_scan
            .fold_billed_row(crate::session_usage::billed_line(type_, trimmed)),
    }
    Some(())
}

#[must_use]
pub fn find_most_recent_session_for_cwd(session_dir: &Path, cwd: &str) -> Option<PathBuf> {
    list_sessions(session_dir)
        .into_iter()
        .find(|info| {
            !info.cwd.is_empty()
                && Path::new(&info.cwd).canonicalize().map_or_else(
                    |_| info.cwd == cwd,
                    |p| {
                        p == Path::new(cwd)
                            .canonicalize()
                            .unwrap_or_else(|_| PathBuf::from(cwd))
                    },
                )
        })
        .map(|info| info.path)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cached_prefix_resume_subtracts_a_duplicate_attribution_once() {
        use std::io::{BufReader, Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("isolated-prefix.jsonl");
        let assistant = r#"{"type":"message","id":"a","timestamp":"2026-10-11T00:00:00.000Z","message":{"role":"assistant","timestamp":1790110000000,"usage":{"input":100,"output":10,"totalTokens":110}}}"#;
        let attribution = r#"{"type":"child_usage_attributed","id":"report","timestamp":"2026-10-11T00:00:00.000Z","targetId":"a","childUsage":{"input":20,"output":2,"totalTokens":22},"aggregateUsage":{"input":120,"output":12,"totalTokens":132}}"#;
        for row in [assistant, attribution] {
            serde_json::from_str::<SessionInfoEntry<'_>>(row).unwrap();
        }
        let prefix = format!("{assistant}\n{attribution}\n");
        fs::write(&path, &prefix).unwrap();
        let mut file = fs::File::open(&path).unwrap();
        let generation = SessionInfoGeneration::from_metadata(&file.metadata().unwrap());
        let mut state = SessionScanState::fresh(generation);
        state
            .scan_from_cursor(&mut BufReader::new(&mut file), generation.len)
            .unwrap();
        assert_eq!(state.offset, generation.len);
        let expected = state.acc.usage_scan.totals();
        let mut cache = SessionInfoScanCache::default();
        cache.store_state(&path, state);
        let cached = cache.states.get(&path).unwrap().clone_for_resume();
        let mut resumed: SessionScanState =
            serde_json::from_slice(&serde_json::to_vec(&cached).unwrap()).unwrap();
        {
            let mut append = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(append, "{attribution}").unwrap();
        }
        let grown_len = file.metadata().unwrap().len();
        assert!(grown_len > cached.offset);
        file.seek(SeekFrom::Start(resumed.offset)).unwrap();
        resumed
            .scan_from_cursor(&mut BufReader::new(&mut file), grown_len)
            .unwrap();
        assert_eq!(resumed.offset, grown_len);
        assert_eq!(resumed.acc.usage_scan.totals(), expected);
        assert_eq!(resumed.acc.usage_scan.retained_entries(), 2);
        drop(file);
        dir.close().unwrap();
    }

    #[test]
    fn attribution_ids_share_the_retained_usage_budget_and_trigger_lru_eviction() {
        let generation = SessionInfoGeneration {
            len: 0,
            dev: 0,
            ino: 0,
            mtime: 0,
            mtime_ns: 0,
            ctime: 0,
            ctime_ns: 0,
        };
        let mut cache = SessionInfoScanCache::default();
        let old_path = Path::new("old.jsonl");
        let new_path = Path::new("new.jsonl");
        let mut old = SessionScanState::fresh(generation);
        old.acc
            .usage_scan
            .fold_message("assistant", Some("assistant"), Some(Usage::default()));
        for index in 1..SESSION_SCAN_MAX_RETAINED_USAGE_ENTRIES {
            let row = format!(
                r#"{{"type":"child_usage_attributed","id":"report-{index}","timestamp":"2026-10-11T00:00:00.000Z","targetId":"assistant","childUsage":{{}},"aggregateUsage":{{}}}}"#
            );
            serde_json::from_str::<SessionInfoEntry<'_>>(&row).unwrap();
            fold_scan_entry(&mut old.acc, &row).unwrap();
        }
        cache.store_state(old_path, old);
        assert_eq!(
            cache.retained_usage_entries,
            SESSION_SCAN_MAX_RETAINED_USAGE_ENTRIES
        );
        let mut new = SessionScanState::fresh(generation);
        new.acc
            .usage_scan
            .fold_message("assistant", Some("assistant"), Some(Usage::default()));
        fold_scan_entry(&mut new.acc, r#"{"type":"child_usage_attributed","id":"new-report","timestamp":"2026-10-11T00:00:00.000Z","targetId":"assistant","childUsage":{},"aggregateUsage":{}}"#).unwrap();
        cache.store_state(new_path, new);
        assert_eq!(
            cache.states.keys().cloned().collect::<Vec<_>>(),
            vec![new_path.to_path_buf()]
        );
        assert_eq!(cache.retained_usage_entries, 2);
        assert_eq!(
            cache.order.values().cloned().collect::<Vec<_>>(),
            vec![new_path.to_path_buf()]
        );
        assert_eq!(cache.ordinal_by_path.len(), 1);
        cache.drop_state(new_path);
        assert!(cache.states.is_empty());
        assert_eq!(cache.retained_usage_entries, 0);
        assert!(cache.order.is_empty());
        assert!(cache.ordinal_by_path.is_empty());
    }
}
