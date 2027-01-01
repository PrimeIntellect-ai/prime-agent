//! `SessionManager`: the stateful session writer (create/new/append/persist,
//! crash repair, index).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use pa_types::session::{
    AgentMessage, EntryBase, FileEntry, GitContext, SessionHeader, SessionState, SessionStateStatus,
};

use super::tree::SessionTree;
use super::{migrate_to_current_version, parse_session_entries, CURRENT_SESSION_VERSION};

#[cfg(test)]
mod tests;

mod append;

mod persist;

mod queries;
use super::{build_session_context, SessionContext};

mod lifecycle;
use super::window;

// `get_session_file_path` has zero external callers; the re-export keeps
// the pub path stable and avoids dead-code churn.
mod ids;
use ids::{create_session_id, generate_id};
pub use ids::{format_iso, format_iso_now, get_session_file_path};

mod header;
use header::{is_valid_rlm_depth, resolve_session_rlm_depth, root_rlm_depth_from_env};
pub use header::{read_latest_session_name, read_session_header, resolve_fork_origin_log_path};

mod git;
pub use git::capture_git_context;

mod repair;
use repair::serialize_entry;
pub use repair::{load_entries_from_file, repair_jsonl_damage};

/// A persist observer; must not break session writes (panics are contained).
pub type SessionPersistListener = Box<dyn Fn(&Path) + Send + Sync>;

#[derive(Default)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    pub parent_session: Option<String>,
    pub rlm_depth: Option<u64>,
}

// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
pub struct SessionManager {
    session_id: String,
    session_file: Option<PathBuf>,
    /// Original path rejected as unreadable/invalid-UTF-8; persisted writes fail closed until switched.
    unreadable_session_file: Option<PathBuf>,
    /// Explicit tree-scoped ephemeral board path for `--no-session` trees.
    ephemeral_board_path: Option<PathBuf>,
    session_dir: PathBuf,
    cwd: PathBuf,
    persist: bool,
    flushed: bool,
    has_assistant_entry: bool,
    append_ownership: super::window::AppendOwnership,
    file_entries: Vec<FileEntry>,
    window: Option<super::window::WindowedSessionStore>,
    by_id: HashMap<String, usize>,
    /// Ids of entries in `file_entries` whose durable disk write failed (kept
    /// in memory by `append_*_retained`), cleared whenever a full rewrite
    /// succeeds or the manager reloads from disk.
    unpersisted_ids: std::collections::HashSet<String>,
    labels_by_id: HashMap<String, String>,
    label_timestamps_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    persist_listeners: Vec<SessionPersistListener>,
    /// Told about each appended row that bills a model call.
    billed_row_sink: Option<super::billed_row::BilledRowSink>,
}

/// The refine transcript's consumed artifacts: the conversation message
/// rows (sequence order) and the in-session refinement history (the audit
/// scan's output). Extracting them directly spares an owned copy of every
/// entry.
#[derive(Debug, Default)]
pub struct RefineTranscriptParts {
    pub messages: Vec<AgentMessage>,
    pub refinement_history: Vec<crate::refinement::RefinementResult>,
}
