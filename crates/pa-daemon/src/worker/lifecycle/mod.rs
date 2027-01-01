//! Session lifecycle on the worker: shutdown, replacement handoff,
//! resume, compaction triggers, and the wait-for-settled arms.

mod compaction;
mod headless_hold;
mod quiescence;
mod scheduling;
mod shutdown;

#[cfg(test)]
mod tests;

#[cfg(test)]
use super::{json, Value, Worker};
#[cfg(test)]
use headless_hold::queued_completion_deliveries;

/// Agents-view visibility is message-based: a resident subagent is visible
/// before its first message; a message-less top-level session is a draft the
/// view hides. A busy turn is live, so a mid-turn roster delta must never
/// classify the running session as a draft.
pub(super) fn active_lifecycle(runtime_kind: &str, messageless: bool, busy: bool) -> &'static str {
    if runtime_kind == "subagent" || !messageless || busy {
        "live"
    } else {
        "draft"
    }
}
