use super::{
    AbortSignal, Admission, Arc, ExecuteOptions, Inner, InternalExecuteResult, ReplKernelManager,
    Request, RestoreResult, SnapshotResult,
};

impl ReplKernelManager {
    pub(crate) async fn wait_for_protocol_repair(
        &self,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        self.inner.wait_for_protocol_repair(signal).await
    }

    pub(crate) fn schedule_snapshot(&self) {
        let inner = Arc::clone(&self.inner);
        if tokio::runtime::Handle::try_current()
            .map(|handle| {
                handle.spawn(async move {
                    inner.schedule_snapshot();
                })
            })
            .is_err()
        {}
    }

    pub(crate) async fn capture_snapshot(
        &self,
        timeout: Option<u64>,
        prune: bool,
    ) -> Option<SnapshotResult> {
        self.inner.capture_snapshot(timeout, prune).await
    }

    pub(crate) async fn perform_restore(&self, protocol_repair: bool) -> Option<RestoreResult> {
        self.inner.perform_restore(protocol_repair).await
    }

    pub(crate) async fn wait_for_active_execution_to_clear_for_reuse(
        &self,
        admission: Admission,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        self.inner
            .wait_for_active_execution_to_clear_for_reuse(admission, signal)
            .await
    }

    pub(crate) async fn ensure_kernel_rebootstrapped(
        &self,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        self.inner.ensure_kernel_rebootstrapped(signal).await
    }

    pub(crate) fn supersede_protocol_repair(&self) {
        self.inner.supersede_protocol_repair();
    }
}

impl Inner {
    fn as_manager(self: &Arc<Self>) -> ReplKernelManager {
        ReplKernelManager {
            inner: Arc::clone(self),
        }
    }

    pub(crate) fn enqueue_request(
        self: &Arc<Self>,
        request: Request,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<InternalExecuteResult>> + Send>,
    > {
        let manager = self.as_manager();
        Box::pin(async move {
            manager
                .enqueue_request(request, opts, execution_timeout_ms)
                .await
        })
    }
}
