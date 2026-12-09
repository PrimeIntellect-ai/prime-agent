use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};

use crate::platform::perms;
use crate::session::manager::format_iso;

#[cfg(all(test, unix))]
pub(crate) mod tests;

#[cfg(all(test, unix))]
pub(crate) static WRITER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) const REQUEST_PAYLOAD_CAPTURE_KEEP: usize = 64;

const WRITE_QUEUE_CAPACITY: usize = REQUEST_PAYLOAD_CAPTURE_KEEP;

pub(crate) const REQUEST_PAYLOAD_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg_attr(not(unix), allow(dead_code))]
struct CaptureJob {
    root: PathBuf,
    dir: PathBuf,
    keep: usize,
    payload: Value,
    model: pa_agent::types::Model,
    session_id: Option<String>,
    request_seq: u64,
    now_ms: u128,
    capture_seq: u64,
    estimate: u64,
}

struct CaptureWriter {
    sender: SyncSender<CaptureJob>,
    queued: Arc<AtomicUsize>,
    retained: Arc<AtomicU64>,
}

impl CaptureWriter {
    /// A writer handle and the receiving end of its bounded queue, which the drain thread owns.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn channel() -> (Self, Receiver<CaptureJob>) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(WRITE_QUEUE_CAPACITY.max(1));
        let writer = CaptureWriter {
            sender,
            queued: Arc::new(AtomicUsize::new(0)),
            retained: Arc::new(AtomicU64::new(0)),
        };
        (writer, receiver)
    }

    /// Hand one request's final outbound body to the queue. Bounded and non-blocking: the
    /// slot is reserved BEFORE the payload clone; the dispatch path never touches the filesystem.
    fn handoff(
        &self,
        capture: &RequestPayloadCapture,
        payload: &Value,
        model: &pa_agent::types::Model,
        session_id: Option<&str>,
        request_seq: u64,
    ) {
        // Reserve the slot first: the counter is the bound the writer releases from, so it
        // must never depend on the send's completion.
        let reserved = self
            .queued
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |queued| {
                (queued < WRITE_QUEUE_CAPACITY).then_some(queued + 1)
            })
            .is_ok();
        if !reserved {
            return;
        }
        let estimate = payload_bytes(payload);
        let budgeted = self
            .retained
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |retained| {
                retained
                    .checked_add(estimate)
                    .filter(|total| *total <= REQUEST_PAYLOAD_BUDGET_BYTES)
            })
            .is_ok();
        if !budgeted {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let job = CaptureJob {
            root: capture.root.clone(),
            dir: capture.dir.clone(),
            keep: capture.keep,
            payload: payload.clone(),
            model: model.clone(),
            session_id: session_id.map(ToString::to_string),
            request_seq,
            now_ms,
            capture_seq: CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed) + 1,
            estimate,
        };
        if self.sender.try_send(job).is_err() {
            // The queue filled inside the reservation window: the job never
            // queued, so its slot and bytes free for the next handoff.
            self.queued.fetch_sub(1, Ordering::Relaxed);
            self.retained.fetch_sub(estimate, Ordering::Relaxed);
        }
    }
}

/// The one writer, armed on the first recorded capture. The detached thread drops captures
/// still queued at exit best-effort, the same contract as the rotating log.
static CAPTURE_WRITER: OnceLock<Option<CaptureWriter>> = OnceLock::new();

/// The process's capture writer, armed on first use: one thread, one bounded queue. `None`
/// (cached) when the thread cannot spawn — the capture stays disabled, best-effort.
fn capture_writer() -> Option<&'static CaptureWriter> {
    CAPTURE_WRITER
        .get_or_init(|| {
            // The wall's Windows arms are inherited-ACL no-ops.
            #[cfg(not(unix))]
            {
                tracing::debug!(
                    "payload capture disabled: owner-only modes are not enforceable on this platform"
                );
                None
            }
            #[cfg(unix)]
            {
                let (writer, receiver) = CaptureWriter::channel();
                let writer_queued = Arc::clone(&writer.queued);
                let writer_retained = Arc::clone(&writer.retained);
                std::thread::Builder::new()
                    .name("request-payload-capture".to_string())
                    .spawn(move || {
                        let writer_queued = writer_queued;
                        let writer_retained = writer_retained;
                        let receiver = receiver;
                        drain_writer(&writer_queued, &writer_retained, &receiver);
                    })
                    .map(|_| writer)
                    .map_err(|error| {
                        tracing::debug!(%error, "payload capture writer thread failed to spawn");
                    })
                    .ok()
            }
        })
        .as_ref()
}

#[derive(Debug, Clone)]
pub(crate) struct RequestPayloadCapture {
    root: PathBuf,
    dir: PathBuf,
    keep: usize,
}

impl RequestPayloadCapture {
    #[must_use]
    pub(crate) fn new(agent_dir: &Path) -> Self {
        Self::at_rooted(
            agent_dir,
            agent_dir.join("logs").join("request-payloads"),
            REQUEST_PAYLOAD_CAPTURE_KEEP,
        )
    }

    #[cfg(all(test, unix))]
    #[must_use]
    pub(crate) fn at(dir: impl Into<PathBuf>, keep: usize) -> Self {
        let dir: PathBuf = dir.into();
        let root = dir.parent().map_or_else(|| dir.clone(), Path::to_path_buf);
        Self::at_rooted(root, dir, keep)
    }

    #[must_use]
    pub(crate) fn at_rooted(
        root: impl Into<PathBuf>,
        dir: impl Into<PathBuf>,
        keep: usize,
    ) -> Self {
        Self {
            root: root.into(),
            dir: dir.into(),
            keep,
        }
    }

    /// Hand one request's final outbound body to the writer (see [`CaptureWriter::handoff`]).
    pub(crate) fn record(
        &self,
        payload: &Value,
        model: &pa_agent::types::Model,
        session_id: Option<&str>,
        request_seq: u64,
    ) {
        if let Some(writer) = capture_writer() {
            writer.handoff(self, payload, model, session_id, request_seq);
        }
    }
}

/// The writer thread: release the job's queue slot as it is taken, then
/// serialize the capture, write it through a private temp file, rename it
/// into place (a reader never sees a partial body), and prune the ring.
/// The body's retained bytes release once its write settles (the job's
/// payload is dropped right after).
#[cfg_attr(not(unix), allow(dead_code))]
fn drain_writer(queued: &Arc<AtomicUsize>, retained: &Arc<AtomicU64>, jobs: &Receiver<CaptureJob>) {
    while let Ok(job) = jobs.recv() {
        queued.fetch_sub(1, Ordering::Relaxed);
        let result = write_capture(&job.root, &job.dir, job.keep, &job);
        retained.fetch_sub(job.estimate, Ordering::Relaxed);
        if let Err(error) = result {
            tracing::debug!(dir = %job.dir.display(), %error, "payload capture write failed");
        }
    }
}

pub(crate) fn payload_bytes(value: &Value) -> u64 {
    const NODE: u64 = 32;
    const TRANSIENT_COPIES: u64 = 3;
    fn tree(value: &Value) -> u64 {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => NODE,
            Value::String(text) => NODE + text.len() as u64,
            Value::Array(items) => NODE + items.iter().map(|item| tree(item) + NODE).sum::<u64>(),
            Value::Object(map) => {
                NODE + map
                    .iter()
                    .map(|(key, item)| key.len() as u64 + tree(item) + NODE + 64)
                    .sum::<u64>()
            }
        }
    }
    tree(value).saturating_mul(TRANSIENT_COPIES)
}

#[cfg_attr(not(unix), allow(dead_code))]
fn capture_envelope(job: &CaptureJob) -> Value {
    let mut envelope = Map::new();
    envelope.insert("ts".to_string(), json!(format_iso(job.now_ms as i64)));
    if let Some(session_id) = &job.session_id {
        envelope.insert("sessionId".to_string(), json!(session_id));
    }
    envelope.insert("model".to_string(), json!(job.model.id));
    if !job.model.provider.is_empty() {
        envelope.insert("provider".to_string(), json!(job.model.provider));
    }
    if !job.model.api.is_empty() {
        envelope.insert("api".to_string(), json!(job.model.api));
    }
    envelope.insert("requestSeq".to_string(), json!(job.request_seq));
    if let Some(request_bytes) = super::measure_request_bytes(&job.payload) {
        envelope.insert("requestBytes".to_string(), json!(request_bytes));
    }
    envelope.insert("payload".to_string(), job.payload.clone());
    Value::Object(envelope)
}

#[cfg_attr(not(unix), allow(dead_code))]
fn write_capture(root: &Path, dir: &Path, keep: usize, job: &CaptureJob) -> std::io::Result<()> {
    use std::io::Write;
    refuse_symlinked_components(root, dir)?;
    perms::create_dir_all_private(dir)?;
    perms::restrict_dir(dir)?;
    let bytes = serde_json::to_vec_pretty(&capture_envelope(job))
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    let name = format!(
        "{}-{}-{:08}.json",
        job.now_ms,
        std::process::id(),
        job.capture_seq
    );
    let target = dir.join(&name);
    let temp = dir.join(format!("{name}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    perms::set_private_mode(&mut options);
    let write = (|| -> std::io::Result<()> {
        {
            let mut file = options.open(&temp)?;
            file.write_all(&bytes)?;
            file.flush()?;
        }
        perms::restrict_file(&temp)?;
        crate::platform::rename_onto(&temp, &target)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write?;
    prune(dir, keep);
    Ok(())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn refuse_symlinked_components(root: &Path, dir: &Path) -> std::io::Result<()> {
    let mut current = root.to_path_buf();
    for component in dir.strip_prefix(root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "{}: the capture directory is not under its trust root",
                dir.display()
            ),
        )
    })? {
        current = current.join(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "{}: refusing the capture: a symlinked path component redirects private writes",
                            current.display()
                        ),
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            let extension = Path::new(name)
                .extension()
                .map(|ext| ext.to_string_lossy().into_owned());
            extension.is_some_and(|extension| {
                extension.eq_ignore_ascii_case("json") || extension.eq_ignore_ascii_case("tmp")
            })
        })
        .collect();
    names.sort();
    let excess = names.len().saturating_sub(keep);
    for name in &names[..excess] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}
