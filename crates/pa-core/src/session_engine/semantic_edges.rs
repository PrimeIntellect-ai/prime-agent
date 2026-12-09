mod compaction;
mod fold;
mod ledger;
mod stream;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

pub(crate) use compaction::{summary_slice_call, SemanticCompaction};
pub use fold::{fold_semantic_edges, is_valid_acp_id, SemanticEdge, SemanticEdgeSet};
pub(crate) use stream::wrap_stream_fn;

pub const MODEL_REQUEST_ID_HEADER: &str = "X-ACP-Model-Request-ID";
pub const AGENT_SESSION_ID_HEADER: &str = "X-ACP-Agent-Session-ID";
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";
pub const ACP_SEMANTIC_EDGES_METADATA_KEY: &str = "ai.prime.acp/semantic-edges-v1";
pub const SEMANTIC_EDGES_LEDGER_FILENAME: &str = "semantic-edges.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildCancelledReason {
    #[serde(rename = "parent_delete")]
    ParentDelete,
    #[serde(rename = "user_cancel")]
    UserCancel,
    #[serde(rename = "close:killed")]
    CloseKilled,
    #[serde(other, rename = "unknown")]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SemanticEdgeLedgerEvent {
    SessionRegistered {
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        spawned_by_request_id: Option<String>,
    },
    RequestStarted {
        request_id: String,
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        compaction_id: Option<String>,
    },
    RequestFinished {
        request_id: String,
    },
    RequestFailed {
        request_id: String,
    },
    CompactionBegun {
        compaction_id: String,
        session_id: String,
    },
    CompactionFinished {
        compaction_id: String,
        status: CompactionStatus,
    },
    ChildReturned {
        session_id: String,
        child_session_id: String,
        request_id: String,
    },
    ChildCancelled {
        session_id: String,
        child_session_id: String,
        request_id: String,
        reason: ChildCancelledReason,
    },
    #[serde(other)]
    Unknown,
}

#[must_use]
pub fn semantic_edge_ledger_path(
    rlm_session_dir: Option<&Path>,
    session_artifact_dir: Option<&Path>,
) -> Option<PathBuf> {
    rlm_session_dir
        .or(session_artifact_dir)
        .map(|dir| dir.join(SEMANTIC_EDGES_LEDGER_FILENAME))
}

#[derive(Debug, Clone)]
pub struct SemanticEdgeIdentity {
    pub session_id: String,
    pub ledger_path: Option<PathBuf>,
    pub parent_session_id: Option<String>,
    pub spawned_by_request_id: Option<String>,
}

fn mint_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[must_use]
pub(crate) fn model_request_headers(
    request_id: &str,
    agent_session_id: Option<&str>,
) -> std::collections::BTreeMap<String, String> {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert(MODEL_REQUEST_ID_HEADER.to_string(), request_id.to_string());
    headers.insert(IDEMPOTENCY_KEY_HEADER.to_string(), request_id.to_string());
    if let Some(session_id) = agent_session_id.filter(|id| is_valid_acp_id(id)) {
        headers.insert(AGENT_SESSION_ID_HEADER.to_string(), session_id.to_string());
    }
    headers
}

#[derive(Debug, Clone)]
struct Turn {
    request_id: String,
    epoch: u64,
    fingerprint: Option<[u8; 32]>,
}

#[derive(Debug, Default)]
struct RecorderState {
    disabled: bool,
    epoch: u64,
    last_turn: Option<Turn>,
    parked_retry: Option<Turn>,
    open_compactions: HashSet<String>,
    cancelled_children: HashSet<String>,
    events: Vec<SemanticEdgeLedgerEvent>,
}

pub struct SemanticEdgeRecorder {
    session_id: String,
    ledger_path: Option<PathBuf>,
    state: Mutex<RecorderState>,
}

impl SemanticEdgeRecorder {
    #[must_use]
    pub fn open(identity: SemanticEdgeIdentity) -> Self {
        let mut state = RecorderState::default();
        let mut existing = Vec::new();
        let replay_failed = match identity.ledger_path.as_deref() {
            None => false,
            Some(path) => match ledger::read_events(path) {
                Ok(None) => false,
                Ok(Some(events)) => {
                    existing = events;
                    false
                }
                Err(error) => {
                    disable(&mut state, path, &error.to_string());
                    true
                }
            },
        };
        if !replay_failed {
            let registered = existing.iter().any(|event| {
                matches!(
                    event,
                    SemanticEdgeLedgerEvent::SessionRegistered { session_id, .. }
                        if session_id == &identity.session_id
                )
            });
            if registered {
                for event in &existing {
                    replay_event(&mut state, &identity.session_id, event);
                }
            } else {
                append_locked(
                    &mut state,
                    &identity.session_id,
                    identity.ledger_path.as_deref(),
                    &SemanticEdgeLedgerEvent::SessionRegistered {
                        session_id: identity.session_id.clone(),
                        parent_session_id: identity.parent_session_id.clone(),
                        spawned_by_request_id: identity.spawned_by_request_id.clone(),
                    },
                );
            }
        }
        Self {
            session_id: identity.session_id,
            ledger_path: identity.ledger_path,
            state: Mutex::new(state),
        }
    }

    fn state(&self) -> MutexGuard<'_, RecorderState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// This session's durable id (carried in `X-ACP-Agent-Session-ID`).
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Snapshot of all ledger events recorded by (or replayed into) this
    /// recorder, including in-memory `--no-session` runs.
    #[must_use]
    pub fn events(&self) -> Vec<SemanticEdgeLedgerEvent> {
        self.state().events.clone()
    }

    fn append(&self, state: &mut RecorderState, event: &SemanticEdgeLedgerEvent) -> bool {
        append_locked(state, &self.session_id, self.ledger_path.as_deref(), event)
    }

    pub(crate) fn start_turn_request(&self, fingerprint: [u8; 32]) -> Option<String> {
        let mut state = self.state();
        let epoch = state.epoch;
        let request_id = state
            .parked_retry
            .take_if(|parked| parked.epoch == epoch && parked.fingerprint == Some(fingerprint))
            .map_or_else(mint_id, |parked| parked.request_id);
        let recorded = self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::RequestStarted {
                request_id: request_id.clone(),
                session_id: self.session_id.clone(),
                compaction_id: None,
            },
        );
        if !recorded {
            return None;
        }
        state.last_turn = Some(Turn {
            request_id: request_id.clone(),
            epoch: state.epoch,
            fingerprint: Some(fingerprint),
        });
        Some(request_id)
    }

    pub fn prepare_turn_retry(&self) {
        let mut state = self.state();
        let parked = state.last_turn.clone();
        state.parked_retry = parked;
    }

    pub fn clear_turn_retry(&self) {
        self.state().parked_retry = None;
    }

    pub(crate) fn finish_request(&self, request_id: &str) {
        let mut state = self.state();
        if let Some(turn) = state
            .last_turn
            .as_mut()
            .filter(|turn| turn.request_id == request_id)
        {
            turn.fingerprint = None;
        }
        self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::RequestFinished {
                request_id: request_id.to_string(),
            },
        );
    }

    pub(crate) fn fail_request(&self, request_id: &str) {
        let mut state = self.state();
        self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::RequestFailed {
                request_id: request_id.to_string(),
            },
        );
    }

    #[must_use]
    pub(crate) fn last_turn_request_id(&self) -> Option<String> {
        self.state()
            .last_turn
            .as_ref()
            .map(|turn| turn.request_id.clone())
    }

    pub fn record_child_returned(
        &self,
        child_session_id: &str,
        child_last_committed_request_id: Option<String>,
    ) {
        let Some(request_id) = child_last_committed_request_id else {
            return;
        };
        let mut state = self.state();
        self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::ChildReturned {
                session_id: self.session_id.clone(),
                child_session_id: child_session_id.to_string(),
                request_id,
            },
        );
    }

    pub fn record_child_cancelled(&self, child_session_id: &str, reason: ChildCancelledReason) {
        let mut state = self.state();
        let Some(request_id) = state.last_turn.as_ref().map(|turn| turn.request_id.clone()) else {
            return;
        };
        if state.cancelled_children.contains(child_session_id) {
            return;
        }
        let recorded = self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::ChildCancelled {
                session_id: self.session_id.clone(),
                child_session_id: child_session_id.to_string(),
                request_id,
                reason,
            },
        );
        if recorded {
            state
                .cancelled_children
                .insert(child_session_id.to_string());
        }
    }
}

#[must_use]
pub fn read_ledger_events(ledger_path: &Path) -> Vec<SemanticEdgeLedgerEvent> {
    match ledger::read_events(ledger_path) {
        Ok(Some(events)) => events,
        Ok(None) | Err(_) => Vec::new(),
    }
}

#[must_use]
pub fn last_committed_request_id(ledger_path: &Path) -> Option<String> {
    match ledger::read_events(ledger_path) {
        Ok(None) | Err(_) => None,
        Ok(Some(events)) => events.into_iter().rev().find_map(|event| match event {
            SemanticEdgeLedgerEvent::RequestFinished { request_id } => Some(request_id),
            _ => None,
        }),
    }
}

fn append_locked(
    state: &mut RecorderState,
    session_id: &str,
    ledger_path: Option<&Path>,
    event: &SemanticEdgeLedgerEvent,
) -> bool {
    if state.disabled {
        return false;
    }
    if let Some(path) = ledger_path {
        if let Err(error) = ledger::append_event(path, event) {
            disable(state, path, &error.to_string());
            return false;
        }
    }
    replay_event(state, session_id, event);
    true
}

fn replay_event(state: &mut RecorderState, session_id: &str, event: &SemanticEdgeLedgerEvent) {
    state.events.push(event.clone());
    match event {
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id,
            session_id: event_session_id,
            compaction_id: None,
        } if event_session_id == session_id => {
            state.last_turn = Some(Turn {
                request_id: request_id.clone(),
                epoch: state.epoch,
                fingerprint: None,
            });
        }
        SemanticEdgeLedgerEvent::CompactionBegun {
            compaction_id,
            session_id: event_session_id,
        } if event_session_id == session_id => {
            state.open_compactions.insert(compaction_id.clone());
        }
        SemanticEdgeLedgerEvent::ChildCancelled {
            session_id: event_session_id,
            child_session_id,
            request_id: _,
            reason: _,
        } if event_session_id == session_id => {
            state.cancelled_children.insert(child_session_id.clone());
        }
        SemanticEdgeLedgerEvent::CompactionFinished {
            compaction_id,
            status,
        } => {
            if state.open_compactions.remove(compaction_id)
                && *status == CompactionStatus::Completed
            {
                state.epoch += 1;
            }
        }
        SemanticEdgeLedgerEvent::RequestStarted { .. }
        | SemanticEdgeLedgerEvent::RequestFinished { .. }
        | SemanticEdgeLedgerEvent::RequestFailed { .. }
        | SemanticEdgeLedgerEvent::SessionRegistered { .. }
        | SemanticEdgeLedgerEvent::CompactionBegun { .. }
        | SemanticEdgeLedgerEvent::ChildReturned { .. }
        | SemanticEdgeLedgerEvent::ChildCancelled { .. }
        | SemanticEdgeLedgerEvent::Unknown => {}
    }
}

fn disable(state: &mut RecorderState, ledger_path: &Path, error: &str) {
    if state.disabled {
        return;
    }
    state.disabled = true;
    state.last_turn = None;
    eprintln!(
        "pa-core: semantic-edge ledger disabled at {}: {error}",
        ledger_path.display()
    );
}
