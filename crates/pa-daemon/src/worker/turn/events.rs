use super::TurnRunner;
use crate::protocol::{create_daemon_event_meta, DaemonOutbound};
use crate::types::SessionActionSnapshot;
use crate::worker::{session_snapshot, OutboundFrame, QueuedItem, SessionCore};
use anyhow::Result;
use serde_json::{json, Map, Value};

impl TurnRunner {
    /// Push a roster delta after a busy flip, so subscribed clients see
    /// live status; the queue's consumer coalesces any racing flush.
    pub(crate) fn push_roster_delta(&self) {
        self.roster_pushes.push();
    }

    /// The run's `agent_start`, tagged with its anchor row: the client's
    /// own admission id for an admitted prompt, or `continuation` for a row
    /// that continues the session's own work. An inbox wake (arrival or
    /// reminder) while the inbox holds an agent message brings a new
    /// delivery, so it is no continuation.
    pub(super) fn agent_start_frame(&self, first: &QueuedItem) -> Value {
        let mut frame = json!({ "type": "agent_start" });
        let inbox = self
            .inbox_engine
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|engine| engine.inbox());
        if let Some(client_id) = first
            .admission_id
            .as_deref()
            .and_then(|id| self.prompt_admissions.client_id(id))
        {
            frame["clientAdmissionId"] = json!(client_id);
        } else if crate::worker::continues_session_work(first)
            && !crate::worker::inbox_wake_delivers_agent_message(first, inbox.as_ref())
        {
            frame["continuation"] = json!(true);
        }
        frame
    }

    /// The post-turn queue projection: an unchanged snapshot stays
    /// silent.
    pub(super) fn emit_action_update(&self, snapshot: &SessionActionSnapshot) -> Result<()> {
        let mut core = self.core.lock().unwrap();
        if core.last_action_snapshot.as_ref() == Some(snapshot) {
            return Ok(());
        }
        core.last_action_snapshot = Some(snapshot.clone());
        let sequence = core.last_event_sequence + 1;
        core.last_event_sequence = sequence;
        let meta = create_daemon_event_meta(
            &core.active_session_id,
            sequence,
            None,
            Some(&core.generation),
        );
        let outbound = DaemonOutbound::SessionEvent {
            active_session_id: core.active_session_id.clone(),
            event: json!({ "type": "session_action_update", "actions": snapshot }),
            meta: Some(meta),
            rest: Map::default(),
        };
        let payload = serde_json::to_vec(&outbound)?;
        drop(core);
        self.events.send(OutboundFrame::session_event(payload));
        Ok(())
    }

    pub(super) fn snapshot_from(core: &SessionCore) -> SessionActionSnapshot {
        session_snapshot(core)
    }

    pub(super) fn emit_turn_event(&self, event: Value) {
        let mut core = self.core.lock().unwrap();
        let sequence = core.last_event_sequence + 1;
        core.last_event_sequence = sequence;
        let meta = create_daemon_event_meta(
            &core.active_session_id,
            sequence,
            None,
            Some(&core.generation),
        );
        let outbound = DaemonOutbound::SessionEvent {
            active_session_id: self.active_session_id.clone(),
            event,
            meta: Some(meta),
            rest: Map::default(),
        };
        let payload = serde_json::to_vec(&outbound).unwrap_or_default();
        drop(core);
        self.events.send(OutboundFrame::session_event(payload));
    }
}
