//! Trace-lineage headers on inference requests: where a session sits in its spawn tree, and the
//! separate remote trace of its auxiliary (non-conversation) calls.

use std::collections::BTreeMap;
use std::sync::Arc;

use pa_agent::stream::StreamFn;

/// The remote trace id of a session's auxiliary calls of one `kind` (compaction, side question, ...).
/// The conversation's own id stays the cache and routing identity; this one only keys the gateway's
/// trace aggregation, so auxiliary calls never join or split the conversation's trace.
pub(crate) fn auxiliary_trace_id(session_id: &str, kind: &str) -> String {
    format!("{session_id}:aux:{kind}")
}

/// The lineage headers of a request: `X-Parent-Session` and `X-Root-Session`, each only when known.
pub(crate) fn lineage_headers(
    parent_session_id: Option<&str>,
    root_session_id: Option<&str>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(parent) = parent_session_id {
        headers.insert(pa_ai::PARENT_SESSION_HEADER.to_string(), parent.to_string());
    }
    if let Some(root) = root_session_id {
        headers.insert(pa_ai::ROOT_SESSION_HEADER.to_string(), root.to_string());
    }
    headers
}

/// The headers of an auxiliary call made by `session_id`: its own trace id, with the owning
/// conversation as parent and the tree's root (the conversation itself for a root session).
pub(crate) fn auxiliary_headers(
    session_id: &str,
    root_session_id: Option<&str>,
    kind: &str,
) -> BTreeMap<String, String> {
    let root = root_session_id.unwrap_or(session_id);
    let mut headers = lineage_headers(Some(session_id), Some(root));
    headers.insert(
        pa_ai::SESSION_ID_HEADER.to_string(),
        auxiliary_trace_id(session_id, kind),
    );
    headers
}

/// Wrap a stream function so every request it makes carries `headers`. A header the request already
/// carries keeps its own value.
pub(crate) fn with_headers(headers: BTreeMap<String, String>, inner: StreamFn) -> StreamFn {
    if headers.is_empty() {
        return inner;
    }
    Arc::new(move |model, context, mut options| {
        let inner = Arc::clone(&inner);
        let headers = headers.clone();
        Box::pin(async move {
            let request_headers = options.headers.get_or_insert_with(BTreeMap::new);
            for (name, value) in headers {
                request_headers.entry(name).or_insert(value);
            }
            inner(model, context, options).await
        })
    })
}
