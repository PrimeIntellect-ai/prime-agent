use std::sync::Arc;

use pa_agent::abort::AbortSignal;

use super::{model_request_headers, SemanticEdgeLedgerEvent, SemanticEdgeRecorder};

impl SemanticEdgeRecorder {
    pub(crate) fn begin_compaction(
        self: &Arc<Self>,
        abort: Option<&AbortSignal>,
    ) -> SemanticCompaction {
        let compaction_id = super::mint_id();
        let mut state = self.state();
        self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::CompactionBegun {
                compaction_id: compaction_id.clone(),
                session_id: self.session_id.clone(),
            },
        );
        SemanticCompaction {
            recorder: Arc::clone(self),
            compaction_id,
            open_slices: std::sync::Mutex::new(Vec::new()),
            committed: false,
            abort: abort.cloned(),
        }
    }
}

pub(crate) struct SemanticCompaction {
    recorder: Arc<SemanticEdgeRecorder>,
    compaction_id: String,
    open_slices: std::sync::Mutex<Vec<String>>,
    committed: bool,
    abort: Option<AbortSignal>,
}

impl SemanticCompaction {
    pub(crate) fn start_slice(&self) -> Option<String> {
        let request_id = super::mint_id();
        let mut state = self.recorder.state();
        let recorded = self.recorder.append(
            &mut state,
            &SemanticEdgeLedgerEvent::RequestStarted {
                request_id: request_id.clone(),
                session_id: self.recorder.session_id.clone(),
                compaction_id: Some(self.compaction_id.clone()),
            },
        );
        if !recorded {
            return None;
        }
        self.open_slices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request_id.clone());
        Some(request_id)
    }

    pub(crate) fn slice_failed(&self, request_id: &str) {
        self.open_slices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|open| open != request_id);
        self.recorder.fail_request(request_id);
    }

    fn slice_resolved(&self, request_id: &str) {
        let mut open = self
            .open_slices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        open.retain(|open| open != request_id);
        open.push(request_id.to_string());
    }

    pub(crate) fn commit(&mut self) {
        self.committed = true;
        for request_id in self.take_open_slices() {
            self.recorder.finish_request(&request_id);
        }
        let mut state = self.recorder.state();
        self.recorder.append(
            &mut state,
            &SemanticEdgeLedgerEvent::CompactionFinished {
                compaction_id: self.compaction_id.clone(),
                status: super::CompactionStatus::Completed,
            },
        );
    }
}

impl SemanticCompaction {
    fn take_open_slices(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .open_slices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

impl Drop for SemanticCompaction {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for request_id in self.take_open_slices() {
            self.recorder.fail_request(&request_id);
        }
        let status = if self
            .abort
            .as_ref()
            .is_some_and(pa_agent::abort::AbortSignal::is_aborted)
        {
            super::CompactionStatus::Cancelled
        } else {
            super::CompactionStatus::Failed
        };
        let mut state = self.recorder.state();
        self.recorder.append(
            &mut state,
            &SemanticEdgeLedgerEvent::CompactionFinished {
                compaction_id: self.compaction_id.clone(),
                status,
            },
        );
    }
}

pub(crate) async fn summary_slice_call<T, F, Fut>(
    compaction: Option<&SemanticCompaction>,
    summary_headers: Option<std::collections::BTreeMap<String, String>>,
    call: F,
) -> anyhow::Result<T>
where
    F: FnOnce(Option<std::collections::BTreeMap<String, String>>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let Some(compaction) = compaction else {
        return call(summary_headers).await;
    };
    let Some(request_id) = compaction.start_slice() else {
        return call(summary_headers).await;
    };
    let mut headers = summary_headers.unwrap_or_default();
    headers.extend(model_request_headers(
        &request_id,
        Some(compaction.recorder.session_id()),
    ));
    let result = call(Some(headers)).await;
    match &result {
        Ok(_) => compaction.slice_resolved(&request_id),
        Err(_) => compaction.slice_failed(&request_id),
    }
    result
}
