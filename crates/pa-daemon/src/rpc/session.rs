use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use pa_agent::agent::Subscription;
use pa_core::kernel::provisioner::KernelReadyGate;
use pa_core::session_engine::engine::SessionEngine;
use pa_core::session_engine::provider_adapter::ProviderTarget;
use pa_core::session_engine::session_events::agent_event_json;
use pa_types::ai::Model;

use super::LineWriter;

pub struct RpcEngineHandle {
    pub engine: Arc<SessionEngine>,
    pub model: Model,
    pub api_key: Option<String>,
    pub provider_target: Arc<std::sync::RwLock<Option<ProviderTarget>>>,
    pub bash_wake: Arc<tokio::sync::Notify>,
    pub session_lease: Option<crate::lease::SessionLease>,
}

pub enum RpcEngineRequest {
    New {
        parent_session: Option<String>,
        cwd: Option<std::path::PathBuf>,
    },
    Open {
        session_path: PathBuf,
        reuse_lease: bool,
        ready_gate: Option<KernelReadyGate>,
    },
}

pub type RpcEngineFactory = Arc<
    dyn Fn(
            RpcEngineRequest,
        ) -> Pin<Box<dyn Future<Output = Result<RpcEngineHandle, String>> + Send>>
        + Send
        + Sync,
>;

pub struct RpcSession {
    handle: Arc<tokio::sync::RwLock<RpcEngineHandle>>,
    writer: LineWriter,
    factory: Option<RpcEngineFactory>,
    subscription: tokio::sync::Mutex<Option<Subscription>>,
    pending_outputs: Arc<tokio::sync::Mutex<Option<Vec<serde_json::Value>>>>,
    replacement: tokio::sync::Mutex<()>,
    pump_epoch: Arc<AtomicU64>,
    replacing: Arc<AtomicBool>,
    signal_shutdown: std::sync::Arc<tokio_util::sync::CancellationToken>,
}

impl RpcSession {
    pub async fn adopt(
        handle: RpcEngineHandle,
        factory: Option<RpcEngineFactory>,
        writer: LineWriter,
    ) -> Self {
        let session = Self {
            handle: Arc::new(tokio::sync::RwLock::new(handle)),
            writer,
            factory,
            subscription: tokio::sync::Mutex::new(None),
            pending_outputs: Arc::new(tokio::sync::Mutex::new(None)),
            replacement: tokio::sync::Mutex::new(()),
            pump_epoch: Arc::new(AtomicU64::new(0)),
            replacing: Arc::new(AtomicBool::new(false)),
            signal_shutdown: std::sync::Arc::new(tokio_util::sync::CancellationToken::new()),
        };
        session.resubscribe().await;
        session
    }

    pub async fn handle(&self) -> tokio::sync::RwLockReadGuard<'_, RpcEngineHandle> {
        self.handle.read().await
    }

    pub async fn handle_mut(&self) -> tokio::sync::RwLockWriteGuard<'_, RpcEngineHandle> {
        self.handle.write().await
    }

    pub async fn set_prompt_response_pending(&self, pending: bool) {
        let mut pending_outputs = self.pending_outputs.lock().await;
        if pending && pending_outputs.is_none() {
            *pending_outputs = Some(Vec::new());
        }
    }

    pub async fn flush_connection_events(&self) {
        let mut pending_outputs = self.pending_outputs.lock().await;
        let buffered = pending_outputs.take().unwrap_or_default();
        for event in buffered {
            self.writer.write(event);
        }
    }

    pub async fn write_connection_output(&self, frame: serde_json::Value) {
        let mut pending_outputs = self.pending_outputs.lock().await;
        if let Some(buffer) = pending_outputs.as_mut() {
            buffer.push(frame);
        } else {
            self.writer.write(frame);
        }
    }

    pub fn pump_generation(&self) -> u64 {
        self.pump_epoch.load(Ordering::SeqCst)
    }

    pub fn is_replacing(&self) -> bool {
        self.replacing.load(Ordering::SeqCst)
    }

    fn replacing_gate(&self) -> ReplacingGate<'_> {
        self.replacing.store(true, Ordering::SeqCst);
        ReplacingGate(&self.replacing)
    }

    pub async fn engine_is_live(&self, engine: &std::sync::Arc<SessionEngine>) -> bool {
        std::sync::Arc::ptr_eq(&self.handle.read().await.engine, engine)
    }

    async fn resubscribe(&self) {
        let engine = self.handle.read().await.engine.clone();
        let subscription =
            Self::engine_subscription(&engine, &self.pending_outputs, &self.writer).await;
        *self.subscription.lock().await = Some(subscription);
    }

    async fn engine_subscription(
        engine: &Arc<SessionEngine>,
        pending_outputs: &Arc<tokio::sync::Mutex<Option<Vec<serde_json::Value>>>>,
        writer: &LineWriter,
    ) -> Subscription {
        let pending_outputs = Arc::clone(pending_outputs);
        let writer = writer.clone();
        engine
            .session
            .agent()
            .subscribe(move |event, _signal| {
                let pending_outputs = Arc::clone(&pending_outputs);
                let writer = writer.clone();
                Box::pin(async move {
                    if let Some(event) = agent_event_json(&event) {
                        let mut pending_outputs = pending_outputs.lock().await;
                        if let Some(buffer) = pending_outputs.as_mut() {
                            buffer.push(event);
                        } else {
                            writer.write(event);
                        }
                    }
                    Ok(())
                })
            })
            .await
    }

    pub fn retire_pumps(&self) {
        self.pump_epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub async fn replacement_lease(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.replacement.lock().await
    }

    pub fn fire_shutdown(&self) {
        self.signal_shutdown.cancel();
    }

    pub fn shutdown_fired(&self) -> bool {
        self.signal_shutdown.is_cancelled()
    }

    /// # Errors
    pub async fn replace_locked(&self, request: RpcEngineRequest) -> Result<(), String> {
        let factory = self
            .factory
            .clone()
            .ok_or_else(|| "Session switching is not wired for this RPC transport".to_string())?;
        if self.signal_shutdown.is_cancelled() {
            return Err("A signal exit is in progress".to_string());
        }
        let mut adopted_lease = None;
        let mut replaced_disposed = None;
        let mut request = request;
        let _replacing = self.replacing_gate();
        self.pump_epoch.fetch_add(1, Ordering::SeqCst);
        {
            let agent = {
                let handle = self.handle.read().await;
                std::sync::Arc::clone(handle.engine.session.agent())
            };
            let shutdown_during_settle = tokio::select! {
                () = agent.wait_for_idle() => false,
                () = self.signal_shutdown.cancelled() => true,
            };
            if shutdown_during_settle {
                return Err("A signal exit is in progress".to_string());
            }
        }
        let mut handle = tokio::select! {
            guard = self.handle.write() => guard,
            () = self.signal_shutdown.cancelled() => {
                return Err("A signal exit is in progress".to_string());
            }
        };
        if let RpcEngineRequest::Open {
            session_path,
            reuse_lease,
            ready_gate,
        } = &mut request
        {
            let canonical = crate::lease::canonical_session_path(session_path);
            let same_path = handle
                .session_lease
                .as_ref()
                .is_some_and(|lease| lease.session_path == canonical);
            if same_path {
                adopted_lease = handle.session_lease.take();
                *reuse_lease = true;
                let (disposed, gate) = tokio::sync::watch::channel(false);
                *ready_gate = Some(Arc::new(move || {
                    let mut gate = gate.clone();
                    Box::pin(async move {
                        let _ = gate.wait_for(|disposed| *disposed).await;
                    })
                }));
                replaced_disposed = Some(disposed);
            }
        }
        let mut replacement = {
            let built = tokio::select! {
                built = factory(request) => built,
                () = self.signal_shutdown.cancelled() => {
                    if adopted_lease.is_some() {
                        handle.session_lease = adopted_lease;
                    }
                    return Err("A signal exit is in progress".to_string());
                }
            };
            match built {
                Ok(replacement) => replacement,
                Err(error) => {
                    if adopted_lease.is_some() {
                        handle.session_lease = adopted_lease;
                    }
                    return Err(error);
                }
            }
        };
        if handle.engine.session.agent().state().await.is_streaming {
            handle.engine.session.agent().abort();
            handle.engine.session.agent().wait_for_idle().await;
        }
        let subscription =
            Self::engine_subscription(&replacement.engine, &self.pending_outputs, &self.writer)
                .await;
        if let Some(subscription) = self.subscription.lock().await.take() {
            subscription.unsubscribe().await;
        }
        let disposed = tokio::select! {
            () = handle.engine.dispose_kernel() => true,
            () = self.signal_shutdown.cancelled() => false,
        };
        if !disposed {
            if adopted_lease.is_some() {
                handle.session_lease = adopted_lease;
            }
            return Err("A signal exit is in progress".to_string());
        }
        if let Some(disposed) = replaced_disposed {
            let _ = disposed.send(true);
        }
        if adopted_lease.is_some() {
            replacement.session_lease = adopted_lease;
        }
        let retired_bash_wake = Arc::clone(&handle.bash_wake);
        *handle = replacement;
        retired_bash_wake.notify_one();
        *self.subscription.lock().await = Some(subscription);
        Ok(())
    }

    /// # Errors
    pub async fn replace(&self, request: RpcEngineRequest) -> Result<(), String> {
        let _lease = self.replacement.lock().await;
        self.replace_locked(request).await
    }

    pub async fn dispose(&self) {
        self.pump_epoch.fetch_add(1, Ordering::SeqCst);
        let engine = self.handle.read().await.engine.clone();
        engine.session.agent().wait_for_idle().await;
        if let Some(subscription) = self.subscription.lock().await.take() {
            subscription.unsubscribe().await;
        }
        engine.dispose_kernel().await;
    }
}

struct ReplacingGate<'a>(&'a AtomicBool);

impl Drop for ReplacingGate<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[cfg(all(test, unix))]
mod tests;
