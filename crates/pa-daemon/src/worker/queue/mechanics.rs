use super::super::{
    Result, SessionCore, Value, VecDeque, WorkerRecoveryJournal, AGENT_MESSAGE_SOURCE,
};
use super::types::{
    Lane, QueueCheckpoint, QueueLanes, QueuePriority, QueuedItem, TurnPolicy, TurnWaiter,
};

/// The turn-execution class restored from a wire `restore_actions` payload;
/// an absent or unknown policy restores as the queued class.
pub(crate) fn restored_turn_policy(payload: &Value) -> TurnPolicy {
    let timing = payload
        .get("executionPolicy")
        .and_then(|policy| policy.get("nextTurnContextTiming"))
        .and_then(Value::as_str);
    match timing {
        Some("preparation") => TurnPolicy::Direct,
        _ => TurnPolicy::Queued,
    }
}

/// Answer the queued prompts waiting on their run's start.
pub(crate) fn release_start_waiters(core: &mut SessionCore) {
    for item in core.steering.iter_mut().chain(core.follow_up.iter_mut()) {
        if let Some(TurnWaiter::Started(started)) = item
            .done
            .take_if(|waiter| matches!(waiter, TurnWaiter::Started(_)))
        {
            let _ = started.send(());
        }
    }
}

/// Priority insertion: walk back only across a lower-priority suffix. Never
/// re-sort a lane (moves and restored order can cross; equal priorities stay FIFO).
pub(crate) fn enqueue_priority(lane: &mut VecDeque<QueuedItem>, item: QueuedItem) {
    lane.insert(priority_index(lane, item.priority), item);
}

/// Where [`enqueue_priority`] inserts an item of `priority`.
pub(crate) fn priority_index(lane: &VecDeque<QueuedItem>, priority: QueuePriority) -> usize {
    let mut index = lane.len();
    while index > 0 && lane[index - 1].priority.rank() < priority.rank() {
        index -= 1;
    }
    index
}

/// Parse the wire `images` array: entries without payload data or a
/// mime type are dropped, not failed — the text still admits.
pub(crate) fn parse_prompt_images(payload: &Value) -> Vec<pa_agent::types::ImageContent> {
    let Some(images) = payload.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    images
        .iter()
        .filter_map(|image| {
            if image.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let data = image.get("data").and_then(Value::as_str)?;
            let mime_type = image.get("mimeType").and_then(Value::as_str)?;
            Some(pa_agent::types::ImageContent {
                data: data.to_string(),
                mime_type: mime_type.to_string(),
            })
        })
        .collect()
}

/// The wire `customMessage` of a prompt/follow-up command: an injected custom
/// row that replaces the turn's user row. `Err` rejects loudly — a malformed
/// notice must not degrade into a plain prompt.
pub(crate) fn parse_custom_message(value: Option<&Value>) -> Result<Option<Value>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let invalid = "Invalid customMessage: expected a custom message object with a customType";
    let Some(object) = value.as_object() else {
        return Err(invalid.to_string());
    };
    if object.get("role").and_then(Value::as_str) != Some("custom") {
        return Err(invalid.to_string());
    }
    let custom_type = object
        .get("customType")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty());
    if custom_type.is_none() {
        return Err(invalid.to_string());
    }
    Ok(Some(value.clone()))
}

/// Clear a withdrawn run's note before publishing an idle, empty queue.
/// Call while holding the core lock; summary readers take core then note too.
pub(crate) fn clear_withdrawn_progress_note(
    core: &SessionCore,
    engine: &dyn crate::engine::SessionEngine,
) {
    if !core.busy && core.steering.is_empty() && core.follow_up.is_empty() {
        engine.clear_progress_note();
    }
}

/// Write one queue-lane recovery checkpoint: under the recovery lock (then
/// the core lock) the lanes and the busy verdict record from the same read.
pub(crate) fn checkpoint_queue_recovery(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core_lock: &std::sync::Mutex<SessionCore>,
    checkpoint: QueueCheckpoint,
) {
    let mut guard = recovery.lock().unwrap();
    let Some(journal) = guard.as_mut() else {
        return;
    };
    // The lanes are read under the recovery lock (a microsecond core hold —
    // never across the journal's fsyncs): no persist interleaves this read.
    let (
        active_session_id,
        session_id,
        session_file,
        lanes,
        turn_in_flight,
        active_turn_started,
        suspended,
    ) = {
        let core = core_lock.lock().unwrap();
        (
            core.active_session_id.clone(),
            core.store
                .as_ref()
                .map(|s| s.session_id().to_string())
                .unwrap_or_default(),
            core.store
                .as_ref()
                .map(|s| s.path.to_string_lossy().to_string()),
            queue_lanes(&core),
            core.busy,
            core.turn_started,
            core.queued_input_suspended,
        )
    };
    let (busy, turn_started, operation) = match checkpoint {
        QueueCheckpoint::Admitted { operation } => (true, active_turn_started, operation),
        // A settled verdict never comes from the lanes alone: a withdrawal landing
        // mid-turn must not flip the journal to idle while the turn still streams,
        // or a crash in that window parks live work.
        QueueCheckpoint::Settle { operation } => (
            turn_in_flight || !lanes.steering.is_empty() || !lanes.follow_up.is_empty(),
            active_turn_started && turn_in_flight,
            operation,
        ),
    };
    // The verdict never publishes over a snapshot that did not
    // persist: the pair rides ONE durable append.
    let _ = journal.record_queue_checkpoint(
        &active_session_id,
        &session_id,
        session_file.as_deref(),
        busy,
        operation,
        &lanes.steering,
        &lanes.follow_up,
        suspended,
        turn_started,
    );
}

pub(crate) fn queue_item_records<'a>(
    items: impl IntoIterator<Item = &'a QueuedItem>,
) -> Vec<crate::journal::WorkerQueueItemRecord> {
    items
        .into_iter()
        .map(|item| crate::journal::WorkerQueueItemRecord {
            message: item.message.clone(),
            priority: Some(item.priority),
            preview: item.preview.clone(),
            custom_message: item.custom_message.clone(),
            queue_key: item.queue_key.clone(),
            queue_visible: item.queue_visible,
            policy: item.policy.journal_value().to_string(),
            forced_batch: item.forced_batch,
            images: item.images.clone(),
        })
        .collect()
}

pub(crate) fn queue_lanes(core: &SessionCore) -> QueueLanes {
    let items = |lane: &VecDeque<QueuedItem>| queue_item_records(lane.iter());
    let mut steering = items(&core.steering);
    let mut follow_up = items(&core.follow_up);
    if let Some((lane, tail)) = &core.unaccepted_turn_tail {
        let remaining: Vec<crate::journal::WorkerQueueItemRecord> =
            tail.iter().flatten().cloned().collect();
        if !remaining.is_empty() {
            let target = match lane {
                Lane::Steering => &mut steering,
                Lane::FollowUp => &mut follow_up,
            };
            let mut combined = Vec::with_capacity(remaining.len() + target.len());
            combined.extend(remaining);
            combined.append(target);
            *target = combined;
        }
    }
    QueueLanes {
        steering,
        follow_up,
    }
}

/// The lane's front item anchors the delivery; under queue mode "all" — or
/// the forced steering batch — the same-class prefix behind it joins as
/// co-delivered rows of ONE turn. A non-batchable front delivers solo
/// (an inbox custom row among them: `TurnPrompt::Injected` carries no
/// batch, so the notice takes its own turn — the sanctioned solo delivery).
pub(crate) fn gather_delivery_batch(core: &mut SessionCore, lane: Lane) -> Vec<QueuedItem> {
    let (items, mode) = match lane {
        Lane::Steering => (&mut core.steering, core.steering_mode.as_str()),
        Lane::FollowUp => (&mut core.follow_up, core.follow_up_mode.as_str()),
    };
    let Some(first) = items.front() else {
        return Vec::new();
    };
    // Only a real pickup starts a new delivery. Empty or parked lanes retain
    // the prior delivery's cancellation and successful completion facts.
    core.turn_cancelled = false;
    core.turn_completed = false;
    core.last_turn_error = None;
    core.last_user_refine_error = None;
    // The armed set forces "all" only when the front item is armed; an un-armed
    // front disarms the batch once no armed item remains queued.
    let forced = lane == Lane::Steering && core.forced_all_steering && first.forced_batch;
    let mut batch = Vec::new();
    if lane == Lane::Steering
        && core.forced_all_steering
        && !forced
        && !items.iter().any(|item| item.forced_batch)
    {
        core.forced_all_steering = false;
    }
    if first.custom_message.is_some()
        || first.policy == TurnPolicy::Direct
        || crate::session_commands::parse_prompt_session_command(&first.message).is_some()
    {
        batch.push(items.pop_front().expect("front checked"));
        return batch;
    }
    let first_policy = first.policy;
    batch.push(items.pop_front().expect("front checked"));
    if forced || mode == "all" {
        while let Some(next) = items.front() {
            if next.policy != first_policy
                || next.custom_message.is_some()
                || (forced && !next.forced_batch)
                || crate::session_commands::parse_prompt_session_command(&next.message).is_some()
            {
                break;
            }
            batch.push(items.pop_front().expect("front checked"));
        }
    }
    batch
}

/// Queue snapshot restore from the worker recovery journal (crash/respawn
/// recovery): the latest persisted lanes for this session.
pub(crate) fn restore_queue_snapshot(
    journal: &WorkerRecoveryJournal,
    active_session_id: &str,
) -> (VecDeque<QueuedItem>, VecDeque<QueuedItem>, bool) {
    fn pending(lanes: Vec<crate::journal::WorkerQueueItemRecord>) -> VecDeque<QueuedItem> {
        lanes
            .into_iter()
            .map(|record| {
                let policy = record.policy();
                // The journal retains the custom row, including the original
                // body. Reconstruct the marker used by clear/pause/status.
                let agent_message = record.custom_message.as_ref().and_then(|row| {
                    (row.get("customType").and_then(Value::as_str) == Some(AGENT_MESSAGE_SOURCE))
                        .then(|| {
                            row.get("details")?
                                .get("message")?
                                .as_str()
                                .map(str::to_string)
                        })
                        .flatten()
                });
                QueuedItem {
                    preview: record.preview,
                    message: record.message,
                    priority: record.priority.unwrap_or_else(|| {
                        if record.custom_message.is_some() {
                            QueuePriority::Background
                        } else {
                            QueuePriority::Human
                        }
                    }),
                    custom_message: record.custom_message,
                    agent_message,
                    queue_key: record.queue_key,
                    admission_id: None,
                    images: record.images,
                    done: None,
                    queue_visible: record.queue_visible,
                    policy,
                    forced_batch: record.forced_batch,
                }
            })
            .collect()
    }

    match journal.latest_queue_snapshot(active_session_id) {
        Some((steering, follow_up, suspended)) => {
            let mut steering = pending(steering);
            let follow_up = pending(follow_up);
            if journal.latest_queue_snapshot_turn_started(active_session_id)
                && steering.front().map(|item| item.message.as_str())
                    != Some(crate::update_restore::UPDATE_RESTART_CONTINUATION_PROMPT)
            {
                steering.push_front(QueuedItem {
                    priority: QueuePriority::Human,
                    preview: None,
                    message: crate::update_restore::UPDATE_RESTART_CONTINUATION_PROMPT.to_string(),
                    custom_message: None,
                    agent_message: None,
                    queue_key: None,
                    admission_id: None,
                    images: Vec::new(),
                    done: None,
                    queue_visible: false,
                    policy: TurnPolicy::Direct,
                    forced_batch: false,
                });
            }
            (steering, follow_up, suspended)
        }
        None => (VecDeque::new(), VecDeque::new(), false),
    }
}
