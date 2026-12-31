//! The ACP semantic-edge ledger (TS `semantic-edges.ts`, the WRITER only):
//! a durable per-session append-only log of model-request events, plus the
//! ids that thread them onto the wire and through child spawns.
//!
//! Ledger events are written before the effects they describe (ledger
//! before wire, a child's return before the notice that triggers the
//! parent's next turn). Provenance is best-effort: the first ledger
//! failure permanently disables the recorder with one warning, and
//! callers stop emitting request ids on the wire rather than weakening
//! that invariant. Edge semantics (the pure fold over one or more
//! ledgers) stay in TS: nothing in the Rust product reads or derives
//! edges yet, so the fold is not ported.
//!
//! The ledger is a SEPARATE owner from the spawn ledger (`rlm_ledger.rs`):
//! topology (spawn/delete records) and request semantics (this ledger)
//! share no records or ids. `ledger.rs` owns the on-disk tail rule,
//! `stream.rs` the stream wrapper, `compaction.rs` the compaction guard,
//! and the tests live in `semantic_edges/tests.rs`.

mod compaction;
mod fold;
mod ledger;
mod stream;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

pub(crate) use compaction::{summary_slice_call, SemanticCompaction};
pub use fold::{fold_semantic_edges, is_valid_acp_id, SemanticEdge, SemanticEdgeSet};
pub(crate) use stream::{wrap_side_stream_fn, wrap_stream_fn};

/// The outbound request-id header (TS `MODEL_REQUEST_ID_HEADER`).
pub const MODEL_REQUEST_ID_HEADER: &str = "X-ACP-Model-Request-ID";
/// The outbound agent-session-id header (`verifiers.v1.semantic.ACP_AGENT_SESSION_ID_HEADER`).
pub const AGENT_SESSION_ID_HEADER: &str = "X-ACP-Agent-Session-ID";
/// The header naming the parent request that spawned this subagent session
/// (the ledger's `spawned_by_request_id`), on every request the session sends.
pub const SPAWNED_BY_REQUEST_ID_HEADER: &str = "X-ACP-Spawned-By-Request-ID";
/// The header saying what the request is for ([`RequestPurpose`]).
pub const REQUEST_PURPOSE_HEADER: &str = "X-ACP-Request-Purpose";
/// The idempotency header carrying the same id (TS `IDEMPOTENCY_KEY_HEADER`).
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";
/// The ACP `_meta` key for exported semantic edges (`verifiers.v1.semantic.ACP_SEMANTIC_EDGES_METADATA_KEY`).
pub const ACP_SEMANTIC_EDGES_METADATA_KEY: &str = "ai.prime.acp/semantic-edges-v1";
/// The ledger's file name inside its owning directory (TS
/// `SEMANTIC_EDGES_LEDGER_FILENAME`).
pub const SEMANTIC_EDGES_LEDGER_FILENAME: &str = "semantic-edges.jsonl";

/// How a compaction settled (TS `CompactionStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    Completed,
    Failed,
    Cancelled,
}

/// What a model request is for. A session's `Turn`s are its conversation and
/// `Compaction`s rewrite it; every other request is a side request, which
/// reads the session and whose reply never joins the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    Turn,
    Compaction,
    SideQuestion,
    Refinement,
    BranchSummary,
    Decision,
    /// A purpose this build does not know, from a newer writer's ledger.
    #[serde(other)]
    Unknown,
}

impl RequestPurpose {
    /// The header value, which is also the ledger's spelling.
    fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Compaction => "compaction",
            Self::SideQuestion => "side_question",
            Self::Refinement => "refinement",
            Self::BranchSummary => "branch_summary",
            Self::Decision => "decision",
            Self::Unknown => "unknown",
        }
    }
}

/// Which parent-side action cancelled a child (the `ChildCancelled`
/// line's actor): a user-facing tool delete, a user cancel, or the
/// session-kill close walk. Daemon lifecycle closes (Shutdown/Replaced)
/// are NOT parent actions and never record the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildCancelledReason {
    /// `rlm.delete_subagent` tore a live child down.
    #[serde(rename = "parent_delete")]
    ParentDelete,
    /// The user cancelled the child's run (`cancel_rlm_child`).
    #[serde(rename = "user_cancel")]
    UserCancel,
    /// The close walk killed the live child (a parent session kill).
    #[serde(rename = "close:killed")]
    CloseKilled,
    /// A reason value this build does not know. The catch-all keeps a future
    /// reason from failing the whole ledger read and disabling the recorder.
    #[serde(other, rename = "unknown")]
    Unknown,
}

/// One ledger line. Field order matches the TS object literals so the
/// serialized bytes are identical (`JSON.stringify` insertion order).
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
    /// A request beside the conversation. It is no turn, so it draws no edge
    /// and settles nothing: the event only names the id on the wire.
    SideRequest {
        request_id: String,
        session_id: String,
        purpose: RequestPurpose,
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
    /// The parent cancelled a child mid-run (nano-rlm #202's
    /// `subagent_cancel`): an action the PARENT took, so like a spawn
    /// it is parent -> child, anchored to the cancelling request (the
    /// parent's last turn); the child's cancelled state is derived from
    /// this line, not carried on it. `reason` names which parent-side
    /// action produced the line — one line covers three actors (`rlm.
    /// delete_subagent`, the TUI user cancel, and the session-kill close
    /// walk), and consumers filter on it; a daemon lifecycle close
    /// (Shutdown/Replaced) records no line at all (it is not a parent
    /// action, so an anchored cancel would be a training-data mislabel).
    ChildCancelled {
        session_id: String,
        child_session_id: String,
        request_id: String,
        reason: ChildCancelledReason,
    },
    /// An event a newer writer appended (TS `JSON.parse` accepts any line
    /// and the replay ignores unknown types): forward-compatible resume.
    #[serde(other)]
    Unknown,
}

/// The one derivation of where a session's ledger lives (TS
/// `semanticEdgeLedgerPath`, "recorder and outbox must agree"): the RLM
/// session dir when the session is a spawned child, else the session
/// artifact dir. `None` keeps the recorder in memory-only mode (ids are
/// still minted and sent, events are not).
#[must_use]
pub fn semantic_edge_ledger_path(
    rlm_session_dir: Option<&Path>,
    session_artifact_dir: Option<&Path>,
) -> Option<PathBuf> {
    rlm_session_dir
        .or(session_artifact_dir)
        .map(|dir| dir.join(SEMANTIC_EDGES_LEDGER_FILENAME))
}

/// The ledgers a session file's session may have written: beside the file for
/// a spawned child, in the artifact dir for a top-level session. A child
/// resumed at top level has written both.
pub(crate) fn session_ledger_paths(session_file: &Path) -> impl Iterator<Item = PathBuf> {
    let artifact_dir = super::harness_digest::session_artifact_dir_for_log(session_file);
    [
        semantic_edge_ledger_path(session_file.parent(), None),
        semantic_edge_ledger_path(None, artifact_dir.as_deref()),
    ]
    .into_iter()
    .flatten()
}

/// Every event the session recorded, as its ledgers hold them.
pub(crate) fn session_ledger_lines(
    session_file: &Path,
    session_id: &str,
) -> Vec<Box<serde_json::value::RawValue>> {
    session_ledger_paths(session_file)
        .flat_map(|path| ledger::read_session_lines(&path, session_id))
        .collect()
}

/// One session's ledger identity: the durable session id the events name,
/// where the ledger lives, and the spawn provenance a child registers with
/// (TS `SemanticEdgeRecorder`'s constructor options).
#[derive(Debug, Clone)]
pub struct SemanticEdgeIdentity {
    pub session_id: String,
    pub ledger_path: Option<PathBuf>,
    pub parent_session_id: Option<String>,
    pub spawned_by_request_id: Option<String>,
}

/// A minted id (TS `mintId`: `randomUUID().replaceAll("-", "")`, 32
/// lowercase hex).
fn mint_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The headers of one side request: `headers`, plus the ids and purpose the
/// session's recorder gives it. Without a recorder, or with a disabled one,
/// the request carries no id.
pub(crate) fn side_request_headers(
    recorder: Option<&SemanticEdgeRecorder>,
    purpose: RequestPurpose,
    headers: Option<BTreeMap<String, String>>,
) -> Option<BTreeMap<String, String>> {
    let Some(ids) = recorder.and_then(|recorder| recorder.start_side_request(purpose)) else {
        return headers;
    };
    let mut headers = headers.unwrap_or_default();
    headers.extend(ids);
    Some(headers)
}

/// The in-flight turn a parked retry may reuse (TS `_lastTurn`): the id,
/// the recorder epoch it minted in, and the turn-body fingerprint captured
/// before the wire call (a replayed turn has none, so it is never reused).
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
    /// Children this parent already cancelled (the durable half of
    /// nano-rlm #202's at-most-once `cancel_recorded` flag): a replay
    /// rebuilds it from the ledger's `child_cancelled` lines.
    cancelled_children: HashSet<String>,
    /// Recorded ledger events in arrival order (populated on replay and on
    /// every append), enabling in-memory semantic-edge export even in
    /// `--no-session` mode where `ledger_path` is `None`.
    events: Vec<SemanticEdgeLedgerEvent>,
}

/// Append-only semantic-edge recorder for one session (TS
/// `SemanticEdgeRecorder`): it only WRITES events; edge semantics live in
/// the TS fold. Constructing one over an existing ledger replays it;
/// registration is idempotent across resumes.
pub struct SemanticEdgeRecorder {
    session_id: String,
    spawned_by_request_id: Option<String>,
    ledger_path: Option<PathBuf>,
    state: Mutex<RecorderState>,
}

impl SemanticEdgeRecorder {
    /// Open (or reopen) this session's recorder: replay the ledger, fold the
    /// replayed events back into memory, and register the session when its
    /// id is not yet on the ledger. A missing or absent ledger starts empty;
    /// a corrupt interior line or an unwritable ledger permanently disables
    /// the recorder with one warning (TS `_disable`).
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
        let mut spawned_by_request_id = identity.spawned_by_request_id.clone();
        if !replay_failed {
            let registered = existing.iter().find_map(|event| match event {
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id,
                    spawned_by_request_id,
                    ..
                } if session_id == &identity.session_id => Some(spawned_by_request_id),
                _ => None,
            });
            if let Some(registered_spawn) = registered {
                // The ledger's registration outlives the identity a resume
                // is opened with, and the wire must agree with the ledger.
                spawned_by_request_id.clone_from(registered_spawn);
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
            spawned_by_request_id,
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

    /// Durable append first, in-memory state second (TS `_append`): a
    /// failed write must not leave commit state pointing at events that
    /// never reached the ledger. Requires the state lock; returns whether
    /// the event recorded (a disabled or failed recorder records nothing).
    fn append(&self, state: &mut RecorderState, event: &SemanticEdgeLedgerEvent) -> bool {
        append_locked(state, &self.session_id, self.ledger_path.as_deref(), event)
    }

    /// The headers one of this session's requests sends: its own id, the
    /// session's, the parent request that spawned the session, and what the
    /// request is for. An id that does not satisfy the ACP id pattern is left
    /// out. A turn's or compaction's id is also its idempotency key. A side
    /// request has none: its resend without images carries another body.
    pub(crate) fn request_headers(
        &self,
        request_id: &str,
        purpose: RequestPurpose,
    ) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::from([
            (MODEL_REQUEST_ID_HEADER.to_string(), request_id.to_string()),
            (
                REQUEST_PURPOSE_HEADER.to_string(),
                purpose.as_str().to_string(),
            ),
        ]);
        for (name, id) in [
            (AGENT_SESSION_ID_HEADER, Some(&self.session_id)),
            (
                SPAWNED_BY_REQUEST_ID_HEADER,
                self.spawned_by_request_id.as_ref(),
            ),
        ] {
            if let Some(id) = id.filter(|id| is_valid_acp_id(id)) {
                headers.insert(name.to_string(), id.clone());
            }
        }
        if matches!(purpose, RequestPurpose::Turn | RequestPurpose::Compaction) {
            headers.insert(IDEMPOTENCY_KEY_HEADER.to_string(), request_id.to_string());
        }
        headers
    }

    /// Record one side request and return its headers; `None` when the
    /// recorder is disabled, so no id reaches the wire that the ledger lacks.
    fn start_side_request(&self, purpose: RequestPurpose) -> Option<BTreeMap<String, String>> {
        let request_id = mint_id();
        let recorded = self.append(
            &mut self.state(),
            &SemanticEdgeLedgerEvent::SideRequest {
                request_id: request_id.clone(),
                session_id: self.session_id.clone(),
                purpose,
            },
        );
        recorded.then(|| self.request_headers(&request_id, purpose))
    }

    /// Mint (or, for a body-identical retry, reuse) the id for one turn
    /// call (TS `startTurnRequest`). `None` means the recorder is disabled:
    /// the call carries no id. A reused retry re-logs `request_started` so
    /// the fold re-claims the failed attempt's returned pending edges.
    pub(crate) fn start_turn_request(&self, fingerprint: [u8; 32]) -> Option<String> {
        let mut state = self.state();
        // A parked retry is consumed only by the body it parked for, in
        // the epoch it parked in (TS `startTurnRequest`'s reuse gate).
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

    /// Park the last turn so the upcoming auto-retry reuses its id (TS
    /// `prepareTurnRetry`).
    pub fn prepare_turn_retry(&self) {
        let mut state = self.state();
        let parked = state.last_turn.clone();
        state.parked_retry = parked;
    }

    /// Drop the parked retry (TS `clearTurnRetry`).
    pub fn clear_turn_retry(&self) {
        self.state().parked_retry = None;
    }

    /// Commit one request (TS `finishRequest`). A finished request is never
    /// re-sent under its id: a retry of a completed reply (an incomplete
    /// reply the turn runner rejected) mints a fresh id, so a gateway that
    /// honors the idempotency key cannot replay the rejected reply. The id
    /// stays the last turn's id for mid-turn child spawns.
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

    /// Fail one request (TS `failRequest`).
    pub(crate) fn fail_request(&self, request_id: &str) {
        let mut state = self.state();
        self.append(
            &mut state,
            &SemanticEdgeLedgerEvent::RequestFailed {
                request_id: request_id.to_string(),
            },
        );
    }

    /// The last turn's request id (TS `lastTurnRequestId`): the id a
    /// mid-turn child spawn anchors to.
    #[must_use]
    pub(crate) fn last_turn_request_id(&self) -> Option<String> {
        self.state()
            .last_turn
            .as_ref()
            .map(|turn| turn.request_id.clone())
    }

    /// The parent claims a child's return (TS `recordChildReturned`): the
    /// child's last committed request, captured at the success point. A
    /// child with nothing committed returns nothing (the no-op).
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

    /// The parent cancelled a child mid-run (nano-rlm #202's
    /// `recordSubagentCancel`, the cancel twin of a spawn: an action the
    /// PARENT took): a parent -> child cancel line anchored to the
    /// parent's last request (the cancelling turn) and naming the
    /// parent-side action in `reason` — a delete, a user cancel, or the
    /// session-kill close walk; a daemon lifecycle close (Shutdown/
    /// Replaced) never reaches here (it is not a parent action, so its
    /// line would mislabel the run). Recorded at most once per child
    /// across resumes. `None` anchors to nothing — a recorder with no
    /// live request (no turn ever started, or the ledger disabled)
    /// records nothing: an absent edge beats a wrong one.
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

/// The last `request_finished` in a ledger: the parent's read of a child's
/// last committed request (the cross-process form of TS's in-process
/// `child.semanticEdges.lastCommittedRequestId`), through the same parser
/// the recorder replays with. A missing ledger, a torn final line, or a
/// corrupt read yields `None` — an absent edge beats a wrong one.
/// Read every committed ledger event from disk. Missing, torn, or corrupt
/// files degrade to an empty list rather than breaking export.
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

/// Durable append first, in-memory state second (TS `_append`): a failed
/// write must not leave commit state pointing at events that never reached
/// the ledger. Requires the state lock.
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

/// Fold one event back into the in-memory state (TS `_replay`): restores
/// turn attribution and compaction epochs after a resume, and retains the
/// event stream for in-memory edge export.
fn replay_event(state: &mut RecorderState, session_id: &str, event: &SemanticEdgeLedgerEvent) {
    state.events.push(event.clone());
    match event {
        // Restores spawn attribution after resume; the fingerprint is
        // unknowable on disk, so a replayed turn is never reused as a
        // parked retry.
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
        // Restores the at-most-once cancel claim after a resume: a
        // reopen must not append a second cancel line for a child the
        // pre-restart session already cancelled.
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
        | SemanticEdgeLedgerEvent::SideRequest { .. }
        | SemanticEdgeLedgerEvent::CompactionBegun { .. }
        | SemanticEdgeLedgerEvent::ChildReturned { .. }
        | SemanticEdgeLedgerEvent::ChildCancelled { .. }
        | SemanticEdgeLedgerEvent::Unknown => {}
    }
}

/// Permanently disable all writes with one warning (TS `_disable`), so the
/// ledger-before-wire invariant is preserved rather than weakened.
fn disable(state: &mut RecorderState, ledger_path: &Path, error: &str) {
    if state.disabled {
        return;
    }
    state.disabled = true;
    // A disabled recorder names no turn: a later spawn would otherwise
    // anchor to a request that is not the in-flight one (TS keeps
    // `_lastTurn`; an absent edge beats a wrong one).
    state.last_turn = None;
    eprintln!(
        "pa-core: semantic-edge ledger disabled at {}: {error}",
        ledger_path.display()
    );
}
