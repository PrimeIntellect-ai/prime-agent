//! Scope-keyed last-good catalog cache with hourly, coalesced refresh.
//!
//! One last-good snapshot per source URL; a scope change discards the
//! previous view (an account's models never leak across scopes).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::fetch::{CatalogFetcher, FetchOutcome};
use crate::offline::is_catalog_offline;
use crate::CATALOG_REFRESH_INTERVAL_MS;

/// The unauthenticated scope shared by both remote catalog URLs.
pub const PUBLIC_SCOPE: &str = "public";

/// Parser turning a fetched payload into the cache's value type.
pub type CatalogParse<T> = Arc<dyn Fn(&serde_json::Value, &str) -> Result<T, String> + Send + Sync>;

#[derive(Clone)]
struct Snapshot<T> {
    scope: String,
    fetched_at: u64,
    etag: Option<String>,
    payload: serde_json::Value,
    models: T,
    persisted: bool,
}

fn disk_snapshot_is_compatible<T>(in_memory: &Snapshot<T>, disk: &Snapshot<T>) -> bool {
    match (&in_memory.etag, &disk.etag) {
        (Some(mem_etag), Some(disk_etag)) => mem_etag == disk_etag,
        (_, None) => in_memory.persisted,
        (None, Some(_)) => false,
    }
}

/// The disk form of a snapshot (`{url, scope, fetchedAt, etag?, payload}`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotFile {
    url: String,
    scope: String,
    fetched_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    payload: serde_json::Value,
}

/// Outcome of one [`CatalogCache::refresh_with_status`] call.
#[derive(Debug, Clone)]
pub struct RefreshResult<T> {
    /// The snapshot served after the refresh (fresh, 304, gated cache hit, or
    /// last-good fallback).
    pub value: Option<T>,
    /// Non-`None` when the network fetch or payload validation failed; `value`
    /// retains the last-good snapshot in that case (except 401/403 revocation).
    pub error: Option<String>,
    /// True when HTTP 401/403 cleared an existing credential-scoped cached snapshot.
    pub cache_cleared: bool,
}

impl<T> RefreshResult<T> {
    fn ok(value: Option<T>) -> Self {
        Self {
            value,
            error: None,
            cache_cleared: false,
        }
    }

    fn err(value: Option<T>, error: String, cache_cleared: bool) -> Self {
        Self {
            value,
            error: Some(error),
            cache_cleared,
        }
    }
}

struct InFlight<T> {
    result: OnceLock<RefreshResult<T>>,
    notify: tokio::sync::Notify,
}

impl<T> InFlight<T> {
    fn new() -> Self {
        Self {
            result: OnceLock::new(),
            notify: tokio::sync::Notify::new(),
        }
    }
}

struct CacheState<T> {
    scope: Option<String>,
    snapshot: Option<Snapshot<T>>,
    pending: Option<Arc<InFlight<T>>>,
    last_attempt: Option<u64>,
    generation: u64,
    snapshot_generation: u64,
}

/// Options for [`CatalogCache::refresh`].
#[derive(Default)]
pub struct RefreshOptions {
    /// Skip the hourly gating window (startup, picker open, auth change).
    pub force: bool,
    /// Extra request headers (credentials for the Prime Inference catalog).
    pub headers: Vec<(String, String)>,
    /// Additional staleness guard consulted before applying any result.
    pub is_current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// The last-good cache for one catalog source.
pub struct CatalogCache<T> {
    url: Arc<str>,
    cache_path: Option<PathBuf>,
    fetcher: Arc<CatalogFetcher>,
    parse: CatalogParse<T>,
    state: Mutex<CacheState<T>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        // Epoch millis fit u64 for any real clock; overflow degrades to the
        // same default as an unreadable clock rather than truncating.
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

impl<T: Clone + Send + Sync + 'static> CatalogCache<T> {
    pub fn new(
        url: &str,
        cache_path: Option<PathBuf>,
        fetcher: Arc<CatalogFetcher>,
        parse: CatalogParse<T>,
    ) -> Self {
        Self {
            url: Arc::from(url),
            cache_path,
            fetcher,
            parse,
            state: Mutex::new(CacheState {
                scope: None,
                snapshot: None,
                pending: None,
                last_attempt: None,
                generation: 0,
                snapshot_generation: 0,
            }),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn cache_path(&self) -> Option<&Path> {
        self.cache_path.as_deref()
    }

    /// Serve the last-good snapshot for `scope`, loading and re-validating the
    /// disk snapshot on first access. A scope change discards the previous
    /// account's view entirely.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned.
    pub fn get(&self, scope: &str) -> Option<T> {
        let mut state = self.state.lock().unwrap();
        if state.scope.as_deref() == Some(scope) {
            return state
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.models.clone());
        }
        state.scope = Some(scope.to_string());
        state.generation += 1;
        state.snapshot_generation += 1;
        state.pending = None;
        state.snapshot = None;
        state.last_attempt = None;
        let path = self.cache_path.clone()?;
        match self.read_snapshot(&path, scope) {
            Ok(snapshot) => {
                let models = snapshot.models.clone();
                state.snapshot = Some(snapshot);
                Some(models)
            }
            // Invalid or missing disk state falls back to the bundled catalog.
            Err(_) => None,
        }
    }

    /// Re-run the parser on the current in-memory snapshot's raw payload and
    /// replace its parsed models in place. Concurrent `clear()`, scope
    /// changes, or fresh snapshot writes supersede the reparse; a parse
    /// failure leaves the last-good models untouched.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned.
    pub fn reparse(&self) {
        let (payload, scope, expected_gen, expected_snapshot_gen) = {
            let state = self.state.lock().unwrap();
            let Some(snapshot) = state.snapshot.as_ref() else {
                return;
            };
            (
                snapshot.payload.clone(),
                snapshot.scope.clone(),
                state.generation,
                state.snapshot_generation,
            )
        };
        let Ok(models) = (self.parse)(&payload, &scope) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if state.generation == expected_gen && state.snapshot_generation == expected_snapshot_gen {
            if let Some(snapshot) = state.snapshot.as_mut() {
                snapshot.models = models;
            }
        }
    }

    /// The scope recorded in the disk snapshot, when one exists: a fresh
    /// process's first auth-scope observation seeds its comparison from it,
    /// so a credential change that predates the process is detected. `None`
    /// when no snapshot is stored, or it belongs to another source URL.
    pub fn stored_scope(&self) -> Option<String> {
        let path = self.cache_path.as_ref()?;
        let bytes = std::fs::read(path).ok()?;
        let stored: SnapshotFile = serde_json::from_slice(&bytes).ok()?;
        (stored.url == self.url.as_ref()).then_some(stored.scope)
    }

    /// Drop the snapshot for `scope` (401/403 revocation); other scopes keep
    /// their own snapshots.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned (a panicking thread held it).
    pub fn clear(&self, scope: &str) {
        let _ = self.clear_scope(scope);
    }

    fn clear_scope(&self, scope: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.scope.as_deref() != Some(scope) {
            return false;
        }
        let had_snapshot = state.snapshot.take().is_some();
        state.snapshot_generation += 1;
        if let Some(path) = &self.cache_path {
            if let Err(error) = std::fs::remove_file(path) {
                // Read-only cache directories do not prevent model discovery.
                tracing::debug!(path = %path.display(), %error, "catalog cache clear failed");
            }
        }
        had_snapshot
    }

    /// Refresh the snapshot for `scope`: coalesces with an in-flight refresh,
    /// skips fetches attempted less than an hour ago unless forced, and
    /// returns the last-good value on every failure path.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned; in debug builds, also if a refresh
    /// settles its shared result twice (the current code never does).
    pub async fn refresh(&self, scope: &str, opts: RefreshOptions) -> Option<T> {
        self.refresh_with_status(scope, opts).await.value
    }

    /// [`CatalogCache::refresh`] returning both the served snapshot and any
    /// non-fatal network/parse error so explicit callers (such as `/reload`)
    /// can report offline fallback while preserving last-good data.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned; in debug builds, also if a refresh
    /// settles its shared result twice (the current code never does).
    pub async fn refresh_with_status(&self, scope: &str, opts: RefreshOptions) -> RefreshResult<T> {
        enum Gate<T> {
            Coalesced(Arc<InFlight<T>>),
            Gated,
            Start(Arc<InFlight<T>>, Option<String>, u64),
        }
        let cached = self.get(scope);
        if is_catalog_offline() {
            return RefreshResult::ok(cached);
        }
        // The mutex guard must never live across an await: decide under the
        // lock, then act outside it.
        let gate = {
            let mut state = self.state.lock().unwrap();
            let coalesced = state
                .pending
                .clone()
                .filter(|_| state.scope.as_deref() == Some(scope));
            if let Some(pending) = coalesced {
                Gate::Coalesced(pending)
            } else {
                let checked_at = state
                    .last_attempt
                    .or_else(|| state.snapshot.as_ref().map(|snapshot| snapshot.fetched_at));
                if !opts.force
                    && checked_at.is_some_and(|at| {
                        now_ms() >= at && now_ms() - at < CATALOG_REFRESH_INTERVAL_MS
                    })
                {
                    Gate::Gated
                } else {
                    state.last_attempt = Some(now_ms());
                    let inflight = Arc::new(InFlight::new());
                    state.pending = Some(Arc::clone(&inflight));
                    let etag = state
                        .snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.etag.clone());
                    Gate::Start(inflight, etag, state.generation)
                }
            }
        };
        let (inflight, etag, generation) = match gate {
            Gate::Coalesced(pending) => return await_inflight(pending).await,
            Gate::Gated => return RefreshResult::ok(cached),
            Gate::Start(inflight, etag, generation) => (inflight, etag, generation),
        };
        // The driver owns the gate's settlement: a caller that drops
        // `refresh` mid-fetch must not leave the shared `pending` gate
        // set with no settle left to run — coalesced callers would await
        // a notify that never comes. The guard resolves the gate as a
        // failed refresh and wakes every waiter.
        let _driver = SettleOnDrop {
            cache: self,
            inflight: Arc::clone(&inflight),
        };
        let result = self.drive_refresh(scope, &opts, etag, generation).await;
        {
            let mut state = self.state.lock().unwrap();
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| Arc::ptr_eq(pending, &inflight))
            {
                state.pending = None;
            }
        }
        if inflight.result.set(result.clone()).is_err() {
            // Only reachable if a future revision settles twice; the first
            // result stays authoritative for all coalesced callers.
            debug_assert!(false, "catalog refresh settled twice");
        }
        inflight.notify.notify_waiters();
        result
    }

    fn is_current(&self, scope: &str, generation: u64, opts: &RefreshOptions) -> bool {
        let state = self.state.lock().unwrap();
        state.scope.as_deref() == Some(scope)
            && state.generation == generation
            && opts.is_current.as_ref().is_none_or(|check| check())
    }

    async fn drive_refresh(
        &self,
        scope: &str,
        opts: &RefreshOptions,
        etag: Option<String>,
        generation: u64,
    ) -> RefreshResult<T> {
        let fetch = self
            .fetcher
            .fetch_with(&self.url, etag.as_deref(), &opts.headers);
        match fetch.await {
            Ok(FetchOutcome::NotModified) => {
                RefreshResult::ok(self.handle_not_modified(scope, opts, generation))
            }
            Ok(FetchOutcome::Fresh { body, etag }) => {
                let payload: serde_json::Value = match serde_json::from_slice(&body) {
                    Ok(payload) => payload,
                    Err(error) => {
                        return RefreshResult::err(
                            self.keep_last_good(scope, generation, opts),
                            format!("invalid catalog JSON: {error}"),
                            false,
                        );
                    }
                };
                let models = match (self.parse)(&payload, scope) {
                    Ok(models) => models,
                    Err(error) => {
                        return RefreshResult::err(
                            self.keep_last_good(scope, generation, opts),
                            error,
                            false,
                        );
                    }
                };
                if !self.is_current(scope, generation, opts) {
                    return RefreshResult::ok(None);
                }
                let snapshot = Snapshot {
                    scope: scope.to_string(),
                    fetched_at: now_ms(),
                    etag,
                    payload,
                    models,
                    persisted: false,
                };
                let served = snapshot.models.clone();
                self.store_snapshot(scope, &snapshot);
                RefreshResult::ok(Some(served))
            }
            Err(error) => {
                let message = error.to_string();
                if self.is_current(scope, generation, opts)
                    && scope != PUBLIC_SCOPE
                    && matches!(error.status(), Some(401 | 403))
                {
                    let cache_cleared = self.clear_scope(scope);
                    return RefreshResult::err(None, message, cache_cleared);
                }
                RefreshResult::err(self.keep_last_good(scope, generation, opts), message, false)
            }
        }
    }

    fn handle_not_modified(
        &self,
        scope: &str,
        opts: &RefreshOptions,
        generation: u64,
    ) -> Option<T> {
        if !self.is_current(scope, generation, opts) {
            return None;
        }
        // Reload the disk snapshot before persisting so external cache merges
        // written after boot are preserved instead of overwritten by the
        // daemon's stale in-memory payload. Only adopt disk when it is
        // compatible with the in-memory version so a failed persist cannot
        // roll back a newer validated snapshot.
        let disk_snapshot =
            self.cache_path
                .as_deref()
                .and_then(|path| match self.read_snapshot(path, scope) {
                    Ok(snapshot) => Some(snapshot),
                    Err(error) => {
                        tracing::debug!(
                            path = %path.display(),
                            %error,
                            "304 refresh could not reload disk snapshot; keeping in-memory snapshot"
                        );
                        None
                    }
                });
        if !self.is_current(scope, generation, opts) {
            return None;
        }
        let (updated, expected_snapshot_gen) = {
            let mut state = self.state.lock().unwrap();
            if state.scope.as_deref() != Some(scope) || state.generation != generation {
                return None;
            }
            let (updated, reloaded_disk) = {
                let snapshot = state.snapshot.as_mut()?;
                match disk_snapshot {
                    Some(mut disk) if disk_snapshot_is_compatible(snapshot, &disk) => {
                        let previous_fetched_at = snapshot.fetched_at.max(disk.fetched_at);
                        if disk.etag.is_none() {
                            disk.etag.clone_from(&snapshot.etag);
                        }
                        disk.fetched_at = now_ms().max(previous_fetched_at);
                        disk.persisted = false;
                        *snapshot = disk;
                        (snapshot.clone(), true)
                    }
                    Some(disk) => {
                        tracing::debug!(
                            in_memory_etag = ?snapshot.etag,
                            disk_etag = ?disk.etag,
                            in_memory_persisted = snapshot.persisted,
                            "304 refresh skipped incompatible disk snapshot; keeping in-memory snapshot"
                        );
                        snapshot.fetched_at = now_ms().max(snapshot.fetched_at);
                        (snapshot.clone(), false)
                    }
                    None => {
                        snapshot.fetched_at = now_ms().max(snapshot.fetched_at);
                        (snapshot.clone(), false)
                    }
                }
            };
            if reloaded_disk {
                state.snapshot_generation += 1;
            }
            (updated, state.snapshot_generation)
        };
        if self.persist_snapshot(&updated) {
            let mut state = self.state.lock().unwrap();
            if state.scope.as_deref() == Some(scope)
                && state.generation == generation
                && state.snapshot_generation == expected_snapshot_gen
            {
                if let Some(current) = state.snapshot.as_mut() {
                    current.persisted = true;
                }
            }
        }
        Some(updated.models)
    }

    fn keep_last_good(&self, scope: &str, generation: u64, opts: &RefreshOptions) -> Option<T> {
        if !self.is_current(scope, generation, opts) {
            return None;
        }
        let state = self.state.lock().unwrap();
        state
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.models.clone())
    }

    fn store_snapshot(&self, scope: &str, snapshot: &Snapshot<T>) {
        let expected_snapshot_gen = {
            let mut state = self.state.lock().unwrap();
            if state.scope.as_deref() != Some(scope) {
                return;
            }
            state.snapshot = Some(snapshot.clone());
            state.snapshot_generation += 1;
            state.snapshot_generation
        };
        if self.persist_snapshot(snapshot) {
            let mut state = self.state.lock().unwrap();
            if state.scope.as_deref() == Some(scope)
                && state.snapshot_generation == expected_snapshot_gen
            {
                if let Some(current) = state.snapshot.as_mut() {
                    current.persisted = true;
                }
            }
        }
    }

    fn persist_snapshot(&self, snapshot: &Snapshot<T>) -> bool {
        let Some(path) = &self.cache_path else {
            return true;
        };
        let stored = SnapshotFile {
            url: self.url.to_string(),
            scope: snapshot.scope.clone(),
            fetched_at: snapshot.fetched_at,
            etag: snapshot.etag.clone(),
            payload: snapshot.payload.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&stored) else {
            return false;
        };
        if let Err(error) = write_atomic(path, &bytes) {
            // Keep the validated in-memory snapshot if persistence fails.
            tracing::debug!(path = %path.display(), %error, "catalog cache write failed");
            return false;
        }
        true
    }

    /// Load + validate a disk snapshot through the parse function; only fully
    /// validated payloads are ever served.
    fn read_snapshot(&self, path: &Path, scope: &str) -> Result<Snapshot<T>, String> {
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let stored: SnapshotFile =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if stored.url.as_str() != self.url.as_ref() || stored.scope != scope {
            return Err("catalog cache belongs to another source or scope".into());
        }
        let models = (self.parse)(&stored.payload, scope)?;
        Ok(Snapshot {
            scope: stored.scope,
            fetched_at: stored.fetched_at,
            etag: stored.etag,
            payload: stored.payload,
            models,
            persisted: true,
        })
    }
}

/// The driving refresh's settle guard: when the driver is dropped before
/// settling, the shared gate is resolved as a failed refresh (`None`) and
/// every waiter is woken.
struct SettleOnDrop<'a, T: Clone + Send + Sync + 'static> {
    cache: &'a CatalogCache<T>,
    inflight: Arc<InFlight<T>>,
}

impl<T: Clone + Send + Sync + 'static> Drop for SettleOnDrop<'_, T> {
    fn drop(&mut self) {
        // The happy path settles before dropping (no await between the
        // settle and the scope exit), so an unset result means the driver
        // was cancelled mid-fetch.
        if self.inflight.result.get().is_some() {
            return;
        }
        {
            let mut state = self.cache.state.lock().unwrap();
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| Arc::ptr_eq(pending, &self.inflight))
            {
                state.pending = None;
            }
        }
        let _ = self.inflight.result.set(RefreshResult::err(
            None,
            "catalog refresh cancelled".to_string(),
            false,
        ));
        self.inflight.notify.notify_waiters();
    }
}

async fn await_inflight<T: Clone>(inflight: Arc<InFlight<T>>) -> RefreshResult<T> {
    loop {
        let notified = inflight.notify.notified();
        if let Some(result) = inflight.result.get() {
            return result.clone();
        }
        notified.await;
        if let Some(result) = inflight.result.get() {
            return result.clone();
        }
    }
}

/// Atomic snapshot write: temp file + rename at mode 0600. The temp file
/// is unique per writer (`pid` + an in-process counter): one agent dir is
/// shared by many processes, and a shared temp path would let concurrent
/// refreshes truncate each other's temp file and publish a malformed snapshot.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    #[cfg(unix)]
    let write = || {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
    };
    #[cfg(not(unix))]
    let write = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
    };
    let mut file = write()?;
    file.write_all(bytes)?;
    file.flush()?;
    std::fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The multi-process snapshot-write invariant (Macroscope on #2576):
    /// a reader racing concurrent `write_atomic` writers always parses a
    /// full document.
    #[test]
    fn concurrent_writers_never_publish_a_malformed_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        write_atomic(&path, br#"{"writer":0}"#).unwrap();
        std::thread::scope(|scope| {
            for writer in 0..4u8 {
                let path = &path;
                scope.spawn(move || {
                    for round in 0..200usize {
                        let payload = format!(
                            r#"{{"writer":{writer},"round":{round},"padding":"{}"}}"#,
                            "x".repeat(round % 7 * 512)
                        );
                        write_atomic(path, payload.as_bytes()).unwrap();
                    }
                });
            }
            scope.spawn(|| {
                for _ in 0..500usize {
                    let bytes = std::fs::read(&path).unwrap();
                    let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                        .expect("the published snapshot always parses");
                    assert!(parsed.get("writer").is_some());
                    std::hint::spin_loop();
                }
            });
        });
        // Every rename consumed its temp: no writer litter remains.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    async fn spawn_scripted_http(responses: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(&response).await;
                let _ = socket.flush().await;
            }
        });
        format!("http://127.0.0.1:{port}/catalog")
    }

    fn http_ok(body: &str, etag: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\netag: {etag}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn http_304() -> Vec<u8> {
        b"HTTP/1.1 304 Not Modified\r\ncontent-length: 0\r\n\r\n".to_vec()
    }

    fn string_list_cache(path: PathBuf, url: &str) -> CatalogCache<Vec<String>> {
        let parse: CatalogParse<Vec<String>> = Arc::new(|payload, _scope| {
            let items = payload
                .get("ids")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| "missing ids".to_string())?;
            let ids: Vec<String> = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if ids.is_empty() {
                return Err("empty ids".into());
            }
            Ok(ids)
        });
        CatalogCache::new(url, Some(path), Arc::new(CatalogFetcher::new()), parse)
    }

    #[tokio::test]
    async fn not_modified_preserves_external_disk_merge_and_bumps_fetched_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let url = spawn_scripted_http(vec![
            http_ok(r#"{"ids":["base-a"]}"#, r#""e1""#),
            http_304(),
        ])
        .await;
        let cache = string_list_cache(path.clone(), &url);

        let initial = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("initial refresh");
        assert_eq!(initial, vec!["base-a"]);

        // Simulate an external tool merging an entry into the disk cache after boot.
        let merged_snapshot = serde_json::json!({
            "url": url,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1u64,
            "etag": r#""e1""#,
            "payload": {"ids": ["base-a", "external-merged"], "extraMeta": "kept"},
        });
        std::fs::write(&path, serde_json::to_vec(&merged_snapshot).unwrap()).unwrap();
        let pre_payload_bytes = serde_json::to_vec(&merged_snapshot["payload"]).unwrap();

        let refreshed = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("304 refresh");
        assert_eq!(refreshed, vec!["base-a", "external-merged"]);
        assert_eq!(
            cache.get(PUBLIC_SCOPE).expect("in-memory updated"),
            vec!["base-a", "external-merged"]
        );

        let stored_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_vec(&stored_after["payload"]).unwrap(),
            pre_payload_bytes,
            "304 must preserve the on-disk merged payload byte-for-byte"
        );
        assert_eq!(stored_after["etag"], r#""e1""#);
        assert!(
            stored_after["fetchedAt"].as_u64().unwrap() > 1,
            "fetchedAt must be bumped"
        );
    }

    #[tokio::test]
    async fn not_modified_preserves_etag_when_external_merge_omits_etag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let url = spawn_scripted_http(vec![
            http_ok(r#"{"ids":["base-a"]}"#, r#""e1""#),
            http_304(),
        ])
        .await;
        let cache = string_list_cache(path.clone(), &url);
        cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("initial refresh");

        let merged_no_etag = serde_json::json!({
            "url": url,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1u64,
            "payload": {"ids": ["base-a", "external-no-etag"]},
        });
        std::fs::write(&path, serde_json::to_vec(&merged_no_etag).unwrap()).unwrap();

        let refreshed = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("304 refresh");
        assert_eq!(refreshed, vec!["base-a", "external-no-etag"]);

        let stored_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored_after["etag"], r#""e1""#);
        assert_eq!(stored_after["payload"], merged_no_etag["payload"]);
        assert!(stored_after["fetchedAt"].as_u64().unwrap() > 1);
    }

    #[tokio::test]
    async fn not_modified_falls_back_to_in_memory_snapshot_when_disk_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let url = spawn_scripted_http(vec![
            http_ok(r#"{"ids":["base-a"]}"#, r#""e1""#),
            http_304(),
        ])
        .await;
        let cache = string_list_cache(path.clone(), &url);
        cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("initial refresh");

        std::fs::write(&path, b"{corrupt").unwrap();

        let refreshed = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("304 fallback");
        assert_eq!(refreshed, vec!["base-a"]);

        let stored_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored_after["payload"],
            serde_json::json!({"ids": ["base-a"]})
        );
        assert_eq!(stored_after["etag"], r#""e1""#);
    }

    #[tokio::test]
    async fn not_modified_keeps_newer_in_memory_snapshot_when_disk_etag_differs() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let recorded_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&recorded_requests);
        let responses = vec![
            http_ok(r#"{"ids":["v2-fresh"]}"#, r#""e2""#),
            http_304(),
            http_304(),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                recorded
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase());
                let _ = socket.write_all(&response).await;
                let _ = socket.flush().await;
            }
        });
        let url = format!("http://127.0.0.1:{port}/catalog");
        let cache = string_list_cache(path.clone(), &url);

        let initial = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("initial v2 refresh");
        assert_eq!(initial, vec!["v2-fresh"]);

        // Simulate a stale older disk snapshot left behind after a failed persist.
        let stale_disk = serde_json::json!({
            "url": url,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1u64,
            "etag": r#""e1""#,
            "payload": {"ids": ["v1-stale"]},
        });
        std::fs::write(&path, serde_json::to_vec(&stale_disk).unwrap()).unwrap();

        let after_304 = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("304 keeps newer in-memory snapshot");
        assert_eq!(after_304, vec!["v2-fresh"]);
        assert_eq!(cache.get(PUBLIC_SCOPE).expect("cached"), vec!["v2-fresh"]);

        let stored_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored_after["payload"],
            serde_json::json!({"ids": ["v2-fresh"]})
        );
        assert_eq!(stored_after["etag"], r#""e2""#);

        // Next refresh must still send If-None-Match: "e2" (no oscillation to "e1").
        let after_second_304 = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("second 304");
        assert_eq!(after_second_304, vec!["v2-fresh"]);
        let reqs = recorded_requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(
            reqs[2].contains(r#"if-none-match: "e2""#),
            "subsequent refresh must keep e2 etag, got: {}",
            reqs[2]
        );
    }

    #[tokio::test]
    async fn not_modified_keeps_unpersisted_snapshot_when_stale_disk_omits_etag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let no_etag_body = r#"{"ids":["v1-no-etag-old"]}"#;
        let http_ok_no_etag = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{no_etag_body}",
            no_etag_body.len()
        )
        .into_bytes();
        let url = spawn_scripted_http(vec![
            http_ok_no_etag,
            http_ok(r#"{"ids":["v2-unpersisted"]}"#, r#""e2""#),
            http_304(),
        ])
        .await;
        let cache = string_list_cache(path.clone(), &url);

        let first = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("first refresh");
        assert_eq!(first, vec!["v1-no-etag-old"]);
        let stale_no_etag_bytes = std::fs::read(&path).unwrap();

        let second = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("second refresh");
        assert_eq!(second, vec!["v2-unpersisted"]);

        // Reproduce the exact state left when the second refresh's persist failed:
        // stale un-etagged file remains on disk and in-memory snapshot is unpersisted.
        std::fs::write(&path, &stale_no_etag_bytes).unwrap();
        {
            let mut state = cache.state.lock().unwrap();
            state.snapshot.as_mut().unwrap().persisted = false;
        }

        let after_304 = cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("304 keeps unpersisted v2");
        assert_eq!(after_304, vec!["v2-unpersisted"]);

        let stored_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored_after["payload"],
            serde_json::json!({"ids": ["v2-unpersisted"]})
        );
        assert_eq!(stored_after["etag"], r#""e2""#);
        assert!(
            cache
                .state
                .lock()
                .unwrap()
                .snapshot
                .as_ref()
                .unwrap()
                .persisted
        );
    }
}
