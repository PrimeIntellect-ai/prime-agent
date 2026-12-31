//! The agent inbox: the daemon-owned store where machine-generated
//! kernel notices (`bash.completed`, `factory.progress`, agent
//! messages, child lifecycle terminals, and heartbeat fires) accumulate
//! per session instead of steering their full rows, plus the
//! `rlm.inbox.read`/`rlm.inbox.count` host requests the agent reads
//! them with. The durable journal (`inbox.jsonl` under the session dir)
//! replays on open, so a daemon restart keeps unread messages. A bash
//! completion the kernel collected through its handle withdraws its
//! message (`bash.consumed`), so a collected job leaves nothing
//! waiting.

mod delivery;
mod store;
mod types;

pub use delivery::{
    arrival_notice, arrival_summary, child_status_notice_fields, create_inbox_notice_row,
    heartbeat_notice_fields, inbox_notice_fields, register_inbox_host_handlers, reminder_notice,
    utc_hh_mm, InboxRouter,
};
pub use store::SessionInbox;
pub use types::{
    InboxArrivals, InboxMessage, InboxNotice, InboxReadFilter, InboxReadHook, InboxRoutingConfig,
    INBOX_COUNT_REQUEST_TYPE, INBOX_JOURNAL_FILE, INBOX_PERSISTENCE_ERROR_CLAUSE,
    INBOX_READ_REQUEST_TYPE, MAX_INBOX_BYTES, MAX_INBOX_ITEMS,
};

#[cfg(test)]
mod tests;
