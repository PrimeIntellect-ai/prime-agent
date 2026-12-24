//! Pure fold over one or more semantic-edge ledgers into a Verifiers
//! `SemanticEdgeSet` (`verifiers/v1/semantic.py`: `ai.prime.acp/semantic-edges-v1`).
//!
//! Edge semantics:
//! - `continuation`: committed turn N -> committed turn N+1 when no completed
//!   compaction intervened.
//! - `compaction_attempt`: pre-compaction committed turn -> each committed
//!   compaction summary slice.
//! - `compaction`: last committed slice of a completed compaction -> next
//!   committed turn (replaces `continuation` across the compaction boundary).
//! - `subagent_call`: parent's `spawned_by_request_id` -> child's first
//!   committed turn.
//! - `subagent_return`: child's `ChildReturned.request_id` -> next committed
//!   parent turn (returned to pending if a parent attempt fails so a retry
//!   re-claims it).
//! - `subagent_cancel`: parent's cancelling `ChildCancelled.request_id` ->
//!   child's last committed turn.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{CompactionStatus, SemanticEdgeLedgerEvent};

/// One semantic edge matching `verifiers.v1.semantic.SemanticEdge`
/// (`extra="forbid"`, `snake_case` wire names).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SemanticEdge {
    pub source_request_id: String,
    pub target_request_id: String,
    #[serde(rename = "type")]
    pub edge_type: String,
}

/// Wire payload for `_meta["ai.prime.acp/semantic-edges-v1"]`, matching
/// `verifiers.v1.semantic.SemanticEdgeSet`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticEdgeSet {
    pub edges: Vec<SemanticEdge>,
}

impl SemanticEdgeSet {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }
}

/// Validate an ACP request or agent-session id against
/// `verifiers.v1.semantic.ACP_REQUEST_ID_PATTERN` (`^[A-Za-z0-9._:-]{1,128}$`).
#[must_use]
pub fn is_valid_acp_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

#[derive(Debug, Default)]
struct SessionFold {
    spawned_by_request_id: Option<String>,
    first_committed_turn: Option<String>,
    last_committed_turn: Option<String>,
    in_flight_turn: Option<String>,
    pending_compaction_source: Option<String>,
    pending_child_returns: Vec<String>,
}

fn restore_turn_claims(
    session: &mut SessionFold,
    claimed_compaction_source: Option<String>,
    claimed_child_returns: Vec<String>,
) {
    if session.pending_compaction_source.is_none() {
        session.pending_compaction_source = claimed_compaction_source;
    }
    if !claimed_child_returns.is_empty() {
        let mut restored = claimed_child_returns;
        for pending in std::mem::take(&mut session.pending_child_returns) {
            if !restored.contains(&pending) {
                restored.push(pending);
            }
        }
        session.pending_child_returns = restored;
    }
}

#[derive(Debug)]
struct OpenCompaction {
    session_id: String,
    anchor_turn_id: Option<String>,
    last_committed_slice: Option<String>,
}

#[derive(Debug)]
enum InFlightRequest {
    Turn {
        session_id: String,
        continuation_source: Option<String>,
        claimed_compaction_source: Option<String>,
        claimed_child_returns: Vec<String>,
    },
    CompactionSlice {
        compaction_id: String,
        anchor_turn_id: Option<String>,
    },
}

/// Fold one or more per-session ledgers (root + descendant children) into a
/// deduplicated, integrity-checked [`SemanticEdgeSet`].
#[must_use]
pub fn fold_semantic_edges(ledgers: &[Vec<SemanticEdgeLedgerEvent>]) -> SemanticEdgeSet {
    let mut sessions: HashMap<String, SessionFold> = HashMap::new();
    let mut open_compactions: HashMap<String, OpenCompaction> = HashMap::new();
    let mut in_flight: HashMap<String, InFlightRequest> = HashMap::new();
    let mut committed_requests: HashSet<String> = HashSet::new();
    let mut returned_child_requests: HashSet<String> = HashSet::new();
    let mut child_cancellations: Vec<(String, String)> = Vec::new();
    let mut raw_edges: Vec<SemanticEdge> = Vec::new();

    for ledger in ledgers {
        for event in ledger {
            match event {
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id,
                    parent_session_id: _,
                    spawned_by_request_id,
                } => {
                    let entry = sessions.entry(session_id.clone()).or_default();
                    if entry.spawned_by_request_id.is_none() {
                        entry
                            .spawned_by_request_id
                            .clone_from(spawned_by_request_id);
                    }
                }
                SemanticEdgeLedgerEvent::CompactionBegun {
                    compaction_id,
                    session_id,
                } => {
                    let anchor_turn_id = sessions
                        .entry(session_id.clone())
                        .or_default()
                        .last_committed_turn
                        .clone();
                    open_compactions.insert(
                        compaction_id.clone(),
                        OpenCompaction {
                            session_id: session_id.clone(),
                            anchor_turn_id,
                            last_committed_slice: None,
                        },
                    );
                }
                SemanticEdgeLedgerEvent::CompactionFinished {
                    compaction_id,
                    status,
                } => {
                    if let Some(compaction) = open_compactions.remove(compaction_id) {
                        if *status == CompactionStatus::Completed {
                            if let Some(slice_id) = compaction.last_committed_slice {
                                sessions
                                    .entry(compaction.session_id)
                                    .or_default()
                                    .pending_compaction_source = Some(slice_id);
                            }
                        }
                    }
                }
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id,
                    session_id,
                    compaction_id: Some(compaction_id),
                } => {
                    let anchor_turn_id = open_compactions
                        .get(compaction_id)
                        .and_then(|compaction| compaction.anchor_turn_id.clone())
                        .or_else(|| {
                            sessions
                                .get(session_id)
                                .and_then(|session| session.last_committed_turn.clone())
                        });
                    in_flight.insert(
                        request_id.clone(),
                        InFlightRequest::CompactionSlice {
                            compaction_id: compaction_id.clone(),
                            anchor_turn_id,
                        },
                    );
                }
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id,
                    session_id,
                    compaction_id: None,
                } => {
                    let abandoned_id = sessions
                        .get_mut(session_id)
                        .and_then(|session| session.in_flight_turn.take());
                    if let Some(abandoned_id) = abandoned_id {
                        if let Some(InFlightRequest::Turn {
                            session_id: abandoned_session_id,
                            claimed_compaction_source,
                            claimed_child_returns,
                            ..
                        }) = in_flight.remove(&abandoned_id)
                        {
                            let session = sessions.entry(abandoned_session_id).or_default();
                            restore_turn_claims(
                                session,
                                claimed_compaction_source,
                                claimed_child_returns,
                            );
                        }
                    }
                    let session = sessions.entry(session_id.clone()).or_default();
                    let claimed_compaction_source = session.pending_compaction_source.take();
                    let claimed_child_returns = std::mem::take(&mut session.pending_child_returns);
                    let continuation_source = if claimed_compaction_source.is_none() {
                        session.last_committed_turn.clone()
                    } else {
                        None
                    };
                    session.in_flight_turn = Some(request_id.clone());
                    in_flight.insert(
                        request_id.clone(),
                        InFlightRequest::Turn {
                            session_id: session_id.clone(),
                            continuation_source,
                            claimed_compaction_source,
                            claimed_child_returns,
                        },
                    );
                }
                SemanticEdgeLedgerEvent::RequestFailed { request_id } => {
                    if let Some(InFlightRequest::Turn {
                        session_id,
                        claimed_compaction_source,
                        claimed_child_returns,
                        ..
                    }) = in_flight.remove(request_id)
                    {
                        let session = sessions.entry(session_id).or_default();
                        if session.in_flight_turn.as_deref() == Some(request_id.as_str()) {
                            session.in_flight_turn = None;
                        }
                        restore_turn_claims(
                            session,
                            claimed_compaction_source,
                            claimed_child_returns,
                        );
                    }
                }
                SemanticEdgeLedgerEvent::RequestFinished { request_id } => {
                    committed_requests.insert(request_id.clone());
                    match in_flight.remove(request_id) {
                        Some(InFlightRequest::CompactionSlice {
                            compaction_id,
                            anchor_turn_id,
                        }) => {
                            if let Some(source) = anchor_turn_id {
                                raw_edges.push(SemanticEdge {
                                    source_request_id: source,
                                    target_request_id: request_id.clone(),
                                    edge_type: "compaction_attempt".to_string(),
                                });
                            }
                            if let Some(compaction) = open_compactions.get_mut(&compaction_id) {
                                compaction.last_committed_slice = Some(request_id.clone());
                            }
                        }
                        Some(InFlightRequest::Turn {
                            session_id,
                            continuation_source,
                            claimed_compaction_source,
                            claimed_child_returns,
                        }) => {
                            let session = sessions.entry(session_id).or_default();
                            if session.in_flight_turn.as_deref() == Some(request_id.as_str()) {
                                session.in_flight_turn = None;
                            }
                            if session.first_committed_turn.is_none() {
                                session.first_committed_turn = Some(request_id.clone());
                            }
                            if let Some(source) = claimed_compaction_source {
                                raw_edges.push(SemanticEdge {
                                    source_request_id: source,
                                    target_request_id: request_id.clone(),
                                    edge_type: "compaction".to_string(),
                                });
                            } else if let Some(source) = continuation_source {
                                raw_edges.push(SemanticEdge {
                                    source_request_id: source,
                                    target_request_id: request_id.clone(),
                                    edge_type: "continuation".to_string(),
                                });
                            }
                            for child_request_id in claimed_child_returns {
                                raw_edges.push(SemanticEdge {
                                    source_request_id: child_request_id,
                                    target_request_id: request_id.clone(),
                                    edge_type: "subagent_return".to_string(),
                                });
                            }
                            session.last_committed_turn = Some(request_id.clone());
                        }
                        None => {}
                    }
                }
                SemanticEdgeLedgerEvent::ChildReturned {
                    session_id,
                    child_session_id: _,
                    request_id,
                } => {
                    // `ChildReturned` is only recorded with a child's last
                    // committed (`RequestFinished`) request id.
                    returned_child_requests.insert(request_id.clone());
                    let session = sessions.entry(session_id.clone()).or_default();
                    if !session.pending_child_returns.contains(request_id) {
                        session.pending_child_returns.push(request_id.clone());
                    }
                }
                SemanticEdgeLedgerEvent::ChildCancelled {
                    session_id: _,
                    child_session_id,
                    request_id,
                    reason: _,
                } => {
                    child_cancellations.push((request_id.clone(), child_session_id.clone()));
                }
                SemanticEdgeLedgerEvent::SideRequest { .. } | SemanticEdgeLedgerEvent::Unknown => {}
            }
        }
    }

    // Cross-session `subagent_call` edges: deterministic order by walking
    // ledgers in caller-supplied order.
    let mut visited_sessions = HashSet::new();
    for ledger in ledgers {
        for event in ledger {
            if let SemanticEdgeLedgerEvent::SessionRegistered { session_id, .. } = event {
                if !visited_sessions.insert(session_id.clone()) {
                    continue;
                }
                if let Some(session) = sessions.get(session_id) {
                    if let (Some(parent_request), Some(child_first)) = (
                        session.spawned_by_request_id.as_ref(),
                        session.first_committed_turn.as_ref(),
                    ) {
                        raw_edges.push(SemanticEdge {
                            source_request_id: parent_request.clone(),
                            target_request_id: child_first.clone(),
                            edge_type: "subagent_call".to_string(),
                        });
                    }
                }
            }
        }
    }

    // Cross-session `subagent_cancel` edges: parent's cancelling request ->
    // child's last committed request.
    for (parent_request_id, child_session_id) in child_cancellations {
        if let Some(child_last) = sessions
            .get(&child_session_id)
            .and_then(|session| session.last_committed_turn.as_ref())
        {
            raw_edges.push(SemanticEdge {
                source_request_id: parent_request_id,
                target_request_id: child_last.clone(),
                edge_type: "subagent_cancel".to_string(),
            });
        }
    }

    // Enforce Verifiers' invariants: committed endpoints, no self-edges,
    // valid ACP id syntax, deduplicated preserving insertion order.
    let is_committed =
        |id: &str| committed_requests.contains(id) || returned_child_requests.contains(id);
    let mut seen = HashSet::new();
    let mut edges = Vec::new();
    for edge in raw_edges {
        if edge.source_request_id == edge.target_request_id {
            continue;
        }
        if !is_valid_acp_id(&edge.source_request_id) || !is_valid_acp_id(&edge.target_request_id) {
            continue;
        }
        if !is_committed(&edge.source_request_id) || !is_committed(&edge.target_request_id) {
            continue;
        }
        if seen.insert(edge.clone()) {
            edges.push(edge);
        }
    }
    SemanticEdgeSet { edges }
}
