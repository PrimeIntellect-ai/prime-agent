//! Queued input: the item model, the lanes, admission, delivery batching,
//! and queue recovery.

mod admission;
mod inbox_wake;
mod mechanics;
mod row_classifiers;
mod types;

pub use types::{Lane, QueuePriority};

pub(crate) use admission::{
    admit_autonomous_follow_up, admit_goal_follow_up, admit_inbox_notice,
    admit_inbox_notice_locked_with_route, admit_inbox_reminder, admit_kernel_notice,
};
pub(crate) use inbox_wake::{
    clear_unaccepted_shown_inbox_items_locked, consume_shown_inbox_items_locked,
    deliver_inbox_arrival_row_for_route_locked, refresh_inbox_wake_rows_locked,
    withdraw_bash_completion_notice, withdraw_drained_inbox_notice,
};
#[cfg(test)]
pub(crate) use inbox_wake::{deliver_inbox_arrival_row_locked, refresh_inbox_wake_rows};
pub(crate) use mechanics::{
    checkpoint_queue_recovery, clear_withdrawn_progress_note, enqueue_priority,
    gather_delivery_batch, parse_custom_message, parse_prompt_images, priority_index, queue_lanes,
    release_start_waiters, restore_queue_snapshot, restored_turn_policy,
};
pub(crate) use row_classifiers::{
    continues_session_work, disarm_background_wake_rows, inbox_wake_delivers_agent_message,
    queued_completion_delivery_rows, row_wakes_a_cell, steering_cuts_run,
};
pub(crate) use row_classifiers::{inbox_notice_intake_error, is_inbox_notice_custom_type};
pub(super) use row_classifiers::{
    is_goal_context_item, is_inbox_notice_item, is_injected_prompt_item, is_rlm_child_status_item,
};
#[cfg(test)]
pub(crate) use types::KERNEL_NOTICE_QUEUE_KEY;
pub(crate) use types::{
    QueueCheckpoint, QueueLanes, QueuedItem, TurnPolicy, TurnSettle, TurnWaiter,
    ABORTED_TURN_SETTLE_ERROR, INBOX_ARRIVAL_QUEUE_KEY, INBOX_REMINDER_QUEUE_KEY,
    PROMPT_ABORTED_BEFORE_DELIVERY, QUEUED_INPUT_SUSPENDED, QUEUED_PROMPT_DELETED,
    SIDE_QUESTION_SETTLE_TIMEOUT,
};
