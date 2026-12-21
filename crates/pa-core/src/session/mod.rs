//! Session entry parsing, migration, context reconstruction, and tree.
pub mod billed_row;
pub mod discovery;
pub mod manager;
pub mod manager_ext;
pub mod tree;
pub mod window;
mod window_cache;

use std::collections::HashMap;

use pa_types::session::EntryBase;
use pa_types::session::{
    AgentMessage, CompactionEntry, CompactionSummaryMessage, CustomMessage, CustomMessageEntry,
    FileEntry,
};
use pa_types::JsonMap;

/// Current on-disk session format version.
pub const CURRENT_SESSION_VERSION: u32 = 3;

/// `custom` entry `customType` marking that this session has already drawn
/// the Anthropic subscription ban-risk warning (operator directive
/// 2026-09-29: the warning fires once per session LIFECYCLE, not once per
/// TUI instance — the shown-state persists in the session's own durable
/// store, exactly like `thread_goal_state`, so a reattach or a resume of
/// the same session reads the row and skips the warning; a genuinely new
/// session, or a fresh auth landing, shows it once). The row's `data` is
/// `{ "shown": true }`.
pub const ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE: &str = "anthropic_subscription_warning_shown";

/// Entry types that can represent user intent (vs. daemon bookkeeping).
pub const CONTENT_ENTRY_TYPES: [&str; 10] = [
    "message",
    "custom_message",
    "custom",
    "model_change",
    "thinking_level_change",
    "service_tier_change",
    "session_info",
    "label",
    "compaction",
    "branch_summary",
];

/// ISO-8601 timestamp -> unix milliseconds (best effort, UTC assumed).
#[must_use]
pub fn timestamp_to_millis(timestamp: &str) -> u64 {
    // Accept common forms: with/without fractional seconds and Z/offset.
    timeparse(timestamp).unwrap_or(0)
}

fn timeparse(timestamp: &str) -> Option<u64> {
    let bytes = timestamp.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        let slice = &bytes[from..to];
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let days = civil_days(year, month, day)?;
    let mut millis = ((days * 86_400) + hour * 3_600 + minute * 60 + second) * 1_000;
    let mut rest = timestamp.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digit_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            return None;
        }
        let mut millis_part: i64 = 0;
        let mut scale: i64 = 100;
        for byte in after_dot.as_bytes()[..digit_len].iter().take(3) {
            millis_part += i64::from(byte - b'0') * scale;
            scale /= 10;
        }
        millis += millis_part;
        rest = &after_dot[digit_len..];
    }
    let rest = rest.trim();
    if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        // UTC / naive timestamp.
    } else if let Some(offset) = rest.strip_prefix('+') {
        let (h, m) = parse_offset(offset)?;
        millis -= h * 3_600_000 + m * 60_000;
    } else {
        let offset = rest.strip_prefix('-')?;
        let (h, m) = parse_offset(offset)?;
        millis += h * 3_600_000 + m * 60_000;
    }
    Some(millis.max(0) as u64)
}

fn parse_offset(offset: &str) -> Option<(i64, i64)> {
    if !offset.is_ascii() {
        return None;
    }
    let (h_str, m_str) = if let Some((h, m)) = offset.split_once(':') {
        if h.len() != 2 || m.len() != 2 {
            return None;
        }
        (h, m)
    } else if offset.len() == 4 {
        (offset.get(..2)?, offset.get(2..)?)
    } else if offset.len() == 2 {
        (offset, "00")
    } else {
        return None;
    };
    if !h_str.bytes().all(|byte| byte.is_ascii_digit())
        || !m_str.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let h: i64 = h_str.parse().ok()?;
    let m: i64 = m_str.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some((h, m))
}

fn civil_days(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Parse a session file body into entries; malformed lines are skipped.
#[must_use]
pub fn parse_session_entries(content: &str) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for line in content.trim().lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<FileEntry>(line) {
            entries.push(entry);
        }
    }
    apply_child_usage_attributions(&mut entries);
    entries
}

/// Fold `child_usage_attributed` aggregates into their target assistant
/// messages so replayed sessions see the same usage the live turn did.
fn apply_child_usage_attributions(entries: &mut [FileEntry]) {
    let mut assistant_index: HashMap<String, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let FileEntry::Message {
            message: AgentMessage::Assistant(_assistant),
            ..
        } = entry
        {
            if let Some(id) = entry.id().map(str::to_string) {
                assistant_index.insert(id, index);
            }
        }
    }
    let mut updates: Vec<(usize, pa_types::ai::Usage)> = Vec::new();
    for entry in entries.iter() {
        if let FileEntry::ChildUsageAttributed { payload, .. } = entry {
            if let Some(&target_index) =
                Some(payload.target_id.as_str()).and_then(|id| assistant_index.get(id))
            {
                updates.push((target_index, payload.aggregate_usage));
            }
        }
    }
    for (index, usage) in updates {
        if let FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        } = &mut entries[index]
        {
            assistant.usage = usage;
        }
    }
}

fn generate_id(existing: &std::collections::HashSet<String>) -> String {
    for _ in 0..100 {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        if !existing.contains(&id) {
            return id;
        }
    }
    uuid::Uuid::new_v4().to_string()
}

/// v1 had no ids; threads are the whole file.
fn migrate_v1_to_v2(entries: &mut [FileEntry]) {
    let mut ids = std::collections::HashSet::new();
    let mut prev_id: Option<String> = None;
    let mut compaction_fixes: Vec<(usize, usize)> = Vec::new();
    let mut position = 0usize;
    for entry in entries.iter_mut() {
        if let FileEntry::Header { header } = entry {
            header.version = Some(2);
            position += 1;
            continue;
        }
        let id = generate_id(&ids);
        ids.insert(id.clone());
        if let Some(base) = entry_base_mut(entry) {
            base.id = Some(id.clone());
            base.parent_id.clone_from(&prev_id);
        }
        prev_id = Some(id);
        // Compaction firstKeptEntryIndex references an earlier entry whose id
        // this pass just assigned; resolve after the loop.
        if let FileEntry::Compaction { payload, .. } = entry {
            if let Some(index) = payload
                .details
                .as_ref()
                .and_then(|details| details.get("firstKeptEntryIndex"))
                .and_then(serde_json::Value::as_u64)
            {
                compaction_fixes.push((position, index as usize));
            }
        }
        position += 1;
    }
    for (compaction_position, target_index) in compaction_fixes {
        let Some(target_id) = entries
            .get(target_index)
            .and_then(|entry| entry.id())
            .map(str::to_string)
        else {
            continue;
        };
        if let FileEntry::Compaction { payload, .. } = &mut entries[compaction_position] {
            payload.first_kept_entry_id = target_id;
        }
    }
}

fn entry_base_mut(entry: &mut FileEntry) -> Option<&mut EntryBase> {
    match entry {
        FileEntry::Header { .. } | FileEntry::Unknown { .. } => None,
        FileEntry::Message { base, .. }
        | FileEntry::ToolStarted { base, .. }
        | FileEntry::ToolProgress { base, .. }
        | FileEntry::ThinkingLevelChange { base, .. }
        | FileEntry::ServiceTierChange { base, .. }
        | FileEntry::ModelChange { base, .. }
        | FileEntry::Compaction { base, .. }
        | FileEntry::BranchSummary { base, .. }
        | FileEntry::Custom { base, .. }
        | FileEntry::ChildUsageAttributed { base, .. }
        | FileEntry::Label { base, .. }
        | FileEntry::SessionInfo { base, .. }
        | FileEntry::SessionState { base, .. }
        | FileEntry::GitState { base, .. }
        | FileEntry::CustomMessage { base, .. } => Some(base),
    }
}

/// v3 renamed the `hookMessage` role to `custom`.
fn migrate_v2_to_v3(entries: &mut [FileEntry]) {
    for entry in entries.iter_mut() {
        if let FileEntry::Header { header } = entry {
            header.version = Some(3);
        }
        // hookMessage -> custom happens through raw JSON (AgentMessage
        // deserializes unknown roles into Unknown); the payload-level
        // rewrite happens in migrate hooks upstream (v2->v3 in the TS port).
    }
}

/// Migrate entries to the current version; true when a rewrite happened.
pub fn migrate_to_current_version(entries: &mut [FileEntry]) -> bool {
    let version = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Header { header } => Some(header.version.unwrap_or(1)),
            _ => None,
        })
        .unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return false;
    }
    if version < 2 {
        migrate_v1_to_v2(entries);
    }
    if version < 3 {
        migrate_v2_to_v3(entries);
    }
    true
}

pub fn migrate_session_entries(entries: &mut [FileEntry]) {
    migrate_to_current_version(entries);
}

/// The latest compaction on a leaf's ancestor path, or the last one anywhere.
#[must_use]
pub fn get_latest_compaction_entry(entries: &[FileEntry]) -> Option<&CompactionEntry> {
    entries.iter().rev().find_map(|entry| match entry {
        FileEntry::Compaction { payload, .. } => Some(payload),
        _ => None,
    })
}

/// Reconstructed conversation state at a leaf.
pub struct SessionContext {
    pub messages: Vec<AgentMessage>,
    pub thinking_level: String,
    pub service_tier: Option<pa_types::ai::ServiceTier>,
    pub model: Option<(String, String)>,
}

/// Walk the parent chain from the leaf, reconstructing the model context
/// (summary-first when a compaction is on the path).
pub fn build_session_context(entries: &[FileEntry], leaf_id: Option<&str>) -> SessionContext {
    let by_id: HashMap<String, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id.to_string(), index)))
        .collect();

    let leaf_index: Option<usize> = match leaf_id {
        Some("") | None => entries.len().checked_sub(1),
        Some(id) => by_id.get(id).copied(),
    };
    let Some(leaf_index) = leaf_index else {
        return empty_context();
    };

    // Path from root to leaf. A corrupt file can hold a parent cycle;
    // the walk must terminate anyway.
    let mut path: Vec<usize> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut current = Some(leaf_index);
    while let Some(index) = current {
        if !visited.insert(index) {
            break;
        }
        path.push(index);
        current = entries[index]
            .parent_id()
            .and_then(|parent_id| by_id.get(parent_id).copied());
    }
    path.reverse();

    let mut thinking_level = "off".to_string();
    let mut service_tier = None;
    let mut model: Option<(String, String)> = None;
    let mut compaction: Option<usize> = None;
    for &index in &path {
        match &entries[index] {
            FileEntry::ThinkingLevelChange { payload, .. } => {
                thinking_level.clone_from(&payload.thinking_level);
            }
            FileEntry::ServiceTierChange { payload, .. } => {
                service_tier = payload.service_tier;
            }
            FileEntry::ModelChange { payload, .. } => {
                model = Some((payload.provider.clone(), payload.model_id.clone()));
            }
            FileEntry::Message {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                model = Some((assistant.provider.clone(), assistant.model.clone()));
            }
            FileEntry::Compaction { .. } => compaction = Some(index),
            _ => {}
        }
    }

    // Only the newest harness digest belongs in the built context (TS #2394)
    // — they are regenerable snapshots: older digest custom messages are
    // skipped at assembly, and a compaction snapshot yields to any digest
    // appended after it. Persisted entries keep every copy.
    let mut newest_digest_path_idx: Option<usize> = None;
    let mut newest_digest_entry_id: Option<String> = None;
    for (path_idx, &index) in path.iter().enumerate().rev() {
        if let FileEntry::CustomMessage { payload, .. } = &entries[index] {
            if payload.custom_type == crate::session_engine::headless::HARNESS_DIGEST_CUSTOM_TYPE {
                newest_digest_path_idx = Some(path_idx);
                newest_digest_entry_id = entries[index].id().map(str::to_string);
                break;
            }
        }
    }
    // Likewise only the newest post-compaction `ipython_state` notice: each copy restates the
    // whole live namespace, and a compaction whose cut point stays put keeps every earlier copy in
    // its retained tail (discussion #3745). Persisted entries keep every copy.
    let newest_kernel_notice_entry_id =
        path.iter().rev().find_map(|&index| match &entries[index] {
            FileEntry::CustomMessage { payload, .. }
                if payload.custom_type
                    == crate::session_engine::ipython_state::IPYTHON_STATE_CUSTOM_TYPE =>
            {
                entries[index].id()
            }
            _ => None,
        });
    let compaction_path_idx = compaction
        .and_then(|compaction_index| path.iter().position(|&index| index == compaction_index));
    // True when the compaction snapshot is the newest digest in context, so
    // every digest custom message is older and skipped entirely.
    let snapshot_outranks_digest = compaction.is_some_and(|compaction_index| {
        let has_snapshot = matches!(
            &entries[compaction_index],
            FileEntry::Compaction { payload, .. } if payload.harness_digest.is_some()
        );
        has_snapshot
            && newest_digest_path_idx.is_none_or(|digest_idx| {
                compaction_path_idx.is_some_and(|compaction_idx| digest_idx < compaction_idx)
            })
    });
    let keep_digest_entry_id = if snapshot_outranks_digest {
        None
    } else {
        newest_digest_entry_id.as_deref()
    };
    // The summary's snapshot yields to any digest appended after the
    // compaction, carrying its fingerprint with it (TS #2400: the summary
    // render skips the digest block the same way).
    let summary_yields_snapshot = newest_digest_path_idx.is_some_and(|digest_idx| {
        compaction_path_idx.is_some_and(|compaction_idx| digest_idx > compaction_idx)
    });

    let mut messages: Vec<AgentMessage> = Vec::new();
    let append_message =
        |entry: &FileEntry, target: &mut Vec<AgentMessage>, keep_digest_entry_id: Option<&str>| {
            match entry {
                FileEntry::Message { message, .. } => target.push(message.clone()),
                FileEntry::CustomMessage { payload, .. } => {
                    if payload.custom_type
                        == crate::session_engine::headless::HARNESS_DIGEST_CUSTOM_TYPE
                        && entry.id() != keep_digest_entry_id
                    {
                        return;
                    }
                    if payload.custom_type
                        == crate::session_engine::ipython_state::IPYTHON_STATE_CUSTOM_TYPE
                        && entry.id() != newest_kernel_notice_entry_id
                    {
                        return;
                    }
                    target.push(AgentMessage::Custom(create_custom_message(payload, entry)));
                }
                FileEntry::BranchSummary { payload, .. } if !payload.summary.is_empty() => {
                    target.push(AgentMessage::BranchSummary(
                        pa_types::session::BranchSummaryMessage {
                            summary: payload.summary.clone(),
                            from_id: payload.from_id.clone(),
                            timestamp: timestamp_to_millis(entry.timestamp()),
                        },
                    ));
                }
                _ => {}
            }
        };

    if let Some(compaction_index) = compaction {
        let payload = match &entries[compaction_index] {
            FileEntry::Compaction { payload, .. } => payload.clone(),
            _ => unreachable!("compaction index checked above"),
        };
        let first_kept_id = payload.first_kept_entry_id.clone();
        let mut retained: Vec<AgentMessage> = Vec::new();
        let mut found_first_kept = false;
        for &index in &path[..path.partition_point(|&i| i < compaction_index)] {
            if Some(entries[index].id().unwrap_or_default().to_string())
                == Some(first_kept_id.clone())
            {
                found_first_kept = true;
            }
            if found_first_kept {
                append_message(&entries[index], &mut retained, keep_digest_entry_id);
            }
        }
        let summary_harness_digest = if summary_yields_snapshot {
            None
        } else {
            payload.harness_digest
        };
        let summary_harness_state_fingerprint = if summary_harness_digest.is_none() {
            None
        } else {
            payload.harness_state_fingerprint
        };
        messages.push(AgentMessage::CompactionSummary(CompactionSummaryMessage {
            summary: payload.summary,
            tokens_before: payload.tokens_before,
            retained_message_count: Some(retained.len() as u64),
            custom_instructions: payload.custom_instructions,
            harness_digest: summary_harness_digest,
            harness_state_fingerprint: summary_harness_state_fingerprint,
            timestamp: timestamp_to_millis(entries[compaction_index].timestamp()),
        }));
        messages.extend(retained);
        for &index in &path[path.partition_point(|&i| i <= compaction_index)..] {
            append_message(&entries[index], &mut messages, keep_digest_entry_id);
        }
    } else {
        for &index in &path {
            append_message(&entries[index], &mut messages, keep_digest_entry_id);
        }
    }

    SessionContext {
        messages,
        thinking_level,
        service_tier,
        model,
    }
}

pub(crate) fn create_custom_message(
    payload: &CustomMessageEntry,
    entry: &FileEntry,
) -> CustomMessage {
    CustomMessage {
        custom_type: payload.custom_type.clone(),
        content: payload.content.clone(),
        display: payload.display,
        details: payload.details.clone(),
        timestamp: timestamp_to_millis(entry.timestamp()),
        rest: JsonMap::new(),
    }
}

fn empty_context() -> SessionContext {
    SessionContext {
        messages: Vec::new(),
        thinking_level: "off".to_string(),
        service_tier: None,
        model: None,
    }
}

#[cfg(test)]
mod context_tests {
    use super::build_session_context;
    use super::parse_session_entries;
    use pa_types::session::AgentMessage;

    fn assistant_json(id: &str, parent: &str, model: &str, usage_in: u64) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": if parent == "null" { serde_json::Value::Null } else { serde_json::json!(parent) },
            "timestamp": "2024-01-01T00:00:00.000Z",
            "message": {
                "role": "assistant",
                "content": [],
                "api": "anthropic-messages",
                "provider": "anthropic",
                "model": model,
                "usage": {
                    "input": usage_in,
                    "output": 1,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": usage_in,
                    "cost": { "input": usage_in, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": usage_in }
                },
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    #[test]
    fn context_walks_parent_chain() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"hi"}}],"timestamp":0}}}}
{assistant_json}
{{"type":"thinking_level_change","id":"t1","parentId":"a1","timestamp":"2024-01-01T00:00:03.000Z","thinkingLevel":"high"}}
{{"type":"model_change","id":"m1","parentId":"t1","timestamp":"2024-01-01T00:00:04.000Z","provider":"openai","modelId":"gpt-x"}}
"#,
            assistant_json = assistant_json("a1", "u1", "claude-x", 10),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        assert_eq!(session_context.thinking_level, "high");
        assert_eq!(
            session_context.model,
            Some(("openai".to_string(), "gpt-x".to_string()))
        );
        assert_eq!(session_context.messages.len(), 2);
        assert!(matches!(session_context.messages[0], AgentMessage::User(_)));
        assert!(matches!(
            session_context.messages[1],
            AgentMessage::Assistant(_)
        ));
    }

    #[test]
    fn compaction_rebuilds_summary_first() {
        let content = String::from(
            r#"
{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}
{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{"role":"user","content":"old","timestamp":0}}
{"type":"message","id":"u2","parentId":"u1","timestamp":"2024-01-01T00:00:02.000Z","message":{"role":"user","content":"kept","timestamp":0}}
{"type":"compaction","id":"c1","parentId":"u2","timestamp":"2024-01-01T00:00:03.000Z","summary":"the story so far","firstKeptEntryId":"u2","tokensBefore":1234}
{"type":"message","id":"u3","parentId":"c1","timestamp":"2024-01-01T00:00:04.000Z","message":{"role":"user","content":"after","timestamp":0}}
"#,
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // Summary message, then kept message, then post-compaction message.
        assert_eq!(session_context.messages.len(), 3);
        match &session_context.messages[0] {
            AgentMessage::CompactionSummary(summary) => {
                assert_eq!(summary.summary, "the story so far");
                assert_eq!(summary.tokens_before, 1234);
                assert_eq!(summary.retained_message_count, Some(1));
            }
            _ => panic!("expected compaction summary first"),
        }
        match &session_context.messages[2] {
            AgentMessage::User(user) => {
                assert_eq!(user.content.text(), "after");
            }
            _ => panic!("expected final user message"),
        }
        // The retained pre-compaction message follows the summary.
        match &session_context.messages[1] {
            AgentMessage::User(user) => assert_eq!(user.content.text(), "kept"),
            _ => panic!("expected retained user message"),
        }
    }

    /// A harness-digest custom entry (TS #2394 fixtures): `display: false`
    /// with the raw digest in details. `parent` is the raw `parentId` JSON
    /// literal (`null` or `"u1"`).
    fn digest_entry_json(id: &str, parent: &str, digest: &str) -> String {
        format!(
            r#"{{"type":"custom_message","id":"{id}","parentId":{parent},"timestamp":"2024-01-01T00:00:00.000Z","customType":"harness_digest","content":"[harness-digest]\n\n{digest}\n</harness_state>","display":false,"details":{{"digest":"{digest}"}}}}"#
        )
    }

    fn digest_rows(session_context: &super::SessionContext) -> Vec<String> {
        session_context
            .messages
            .iter()
            .filter_map(|message| match message {
                AgentMessage::Custom(custom) if custom.custom_type == "harness_digest" => custom
                    .details
                    .as_ref()
                    .and_then(|details| details.get("digest"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .collect()
    }

    fn summary_digest(session_context: &super::SessionContext) -> Option<String> {
        session_context
            .messages
            .iter()
            .find_map(|message| match message {
                AgentMessage::CompactionSummary(summary) => summary.harness_digest.clone(),
                _ => None,
            })
    }

    #[test]
    fn context_keeps_only_the_newest_harness_digest() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":"hello","timestamp":0}}}}
{digest_a}
{{"type":"message","id":"m2","parentId":"d1","timestamp":"2024-01-01T00:00:03.000Z","message":{{"role":"user","content":"reply","timestamp":0}}}}
{digest_b}
"#,
            digest_a = digest_entry_json("d1", "\"u1\"", "digest-a"),
            digest_b = digest_entry_json("d2", "\"m2\"", "digest-b"),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // Only the newest digest custom message rides the built session_context;
        // older copies are regenerable redundancy (TS #2394).
        assert_eq!(digest_rows(&session_context), vec!["digest-b".to_string()]);
        // Non-digest rows keep their order.
        assert_eq!(session_context.messages.len(), 3);
    }

    #[test]
    fn context_drops_retained_digests_when_the_compaction_snapshot_is_newer() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{digest_a}
{{"type":"message","id":"u2","parentId":"d1","timestamp":"2024-01-01T00:00:02.000Z","message":{{"role":"user","content":"kept","timestamp":0}}}}
{{"type":"compaction","id":"c1","parentId":"u2","timestamp":"2024-01-01T00:00:03.000Z","summary":"the story so far","firstKeptEntryId":"d1","tokensBefore":1234,"harnessDigest":"snapshot digest","harnessStateFingerprint":"fp-snapshot"}}
{{"type":"message","id":"u3","parentId":"c1","timestamp":"2024-01-01T00:00:04.000Z","message":{{"role":"user","content":"after","timestamp":0}}}}
"#,
            digest_a = digest_entry_json("d1", "null", "retained digest"),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // The snapshot outranks every retained digest copy, so no digest
        // custom message rides the session_context and the summary keeps its
        // snapshot (with the fingerprint of the state behind it).
        assert!(digest_rows(&session_context).is_empty());
        assert_eq!(
            summary_digest(&session_context).as_deref(),
            Some("snapshot digest")
        );
        match &session_context.messages[0] {
            AgentMessage::CompactionSummary(summary) => {
                assert_eq!(
                    summary.harness_state_fingerprint.as_deref(),
                    Some("fp-snapshot")
                );
            }
            _ => panic!("expected compaction summary first"),
        }
    }

    #[test]
    fn context_keeps_the_newest_post_compaction_digest_and_drops_the_snapshot() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":"q","timestamp":0}}}}
{{"type":"compaction","id":"c1","parentId":"u1","timestamp":"2024-01-01T00:00:02.000Z","summary":"the story so far","firstKeptEntryId":"u1","tokensBefore":1234,"harnessDigest":"snapshot digest","harnessStateFingerprint":"fp-snapshot"}}
{digest_b}
"#,
            digest_b = digest_entry_json("d2", "\"c1\"", "newest digest"),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // A digest appended after the compaction outranks the snapshot: the
        // summary yields its digest block (and fingerprint), and only the
        // newest digest custom message rides the session_context.
        assert_eq!(
            digest_rows(&session_context),
            vec!["newest digest".to_string()]
        );
        assert_eq!(summary_digest(&session_context), None);
        match &session_context.messages[0] {
            AgentMessage::CompactionSummary(summary) => {
                assert_eq!(summary.harness_digest, None);
                assert_eq!(summary.harness_state_fingerprint, None);
            }
            _ => panic!("expected compaction summary first"),
        }
    }

    #[test]
    fn context_keeps_the_newest_retained_digest_when_the_compaction_has_no_snapshot() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{digest_old}
{digest_new}
{{"type":"message","id":"u3","parentId":"d2","timestamp":"2024-01-01T00:00:03.000Z","message":{{"role":"user","content":"kept","timestamp":0}}}}
{{"type":"compaction","id":"c1","parentId":"u3","timestamp":"2024-01-01T00:00:04.000Z","summary":"the story so far","firstKeptEntryId":"d1","tokensBefore":1234}}
{{"type":"message","id":"u4","parentId":"c1","timestamp":"2024-01-01T00:00:05.000Z","message":{{"role":"user","content":"after","timestamp":0}}}}
"#,
            digest_old = digest_entry_json("d1", "null", "retained old"),
            digest_new = digest_entry_json("d2", "\"d1\"", "retained newest"),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // A compaction without a snapshot never suppresses the retained
        // digests; only the newest one rides the session_context.
        assert_eq!(
            digest_rows(&session_context),
            vec!["retained newest".to_string()]
        );
        assert_eq!(summary_digest(&session_context), None);
    }

    #[test]
    fn child_usage_attribution_folds_into_assistant() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{assistant}
{{"type":"child_usage_attributed","id":"c1","parentId":"a1","timestamp":"2024-01-01T00:00:02.000Z","targetId":"a1","origin":"spawn_task","childUsage":{{"input":50,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":55,"cost":{{"input":50,"output":5,"cacheRead":0,"cacheWrite":0,"total":55}}}},"aggregateUsage":{{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":110,"cost":{{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"total":110}}}}}}
"#,
            assistant = assistant_json("a1", "null", "m", 10),
        );
        let entries = parse_session_entries(&content);
        // The folded usage replaces the stored one on replay.
        if let Some(pa_types::session::FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        }) = entries.iter().find(|entry| entry.id() == Some("a1"))
        {
            assert_eq!(assistant.usage.input, 100);
        } else {
            panic!("assistant entry missing");
        }
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::timestamp_to_millis;

    #[test]
    fn parses_short_fractions_and_compact_iso_offsets() {
        let base = 1_704_067_200_000u64; // 2024-01-01T00:00:00Z
        let cases = [
            ("2024-01-01T00:00:00Z", base),
            ("2024-01-01T00:00:00z", base),
            ("2024-01-01T00:00:00.1Z", base + 100),
            ("2024-01-01T00:00:00.100Z", base + 100),
            ("2024-01-01T00:00:00.12Z", base + 120),
            ("2024-01-01T00:00:00.120Z", base + 120),
            ("2024-01-01T00:00:00.012Z", base + 12),
            ("2024-01-01T00:00:00.123Z", base + 123),
            ("2024-01-01T00:00:00.123456Z", base + 123),
            (
                "2024-01-01T00:00:00+05:30",
                base - (5 * 3_600_000 + 30 * 60_000),
            ),
            (
                "2024-01-01T00:00:00+0530",
                base - (5 * 3_600_000 + 30 * 60_000),
            ),
            (
                "2024-01-01T00:00:00-03:30",
                base + (3 * 3_600_000 + 30 * 60_000),
            ),
            (
                "2024-01-01T00:00:00-0330",
                base + (3 * 3_600_000 + 30 * 60_000),
            ),
            (
                "2024-01-01T00:00:00-0530",
                base + (5 * 3_600_000 + 30 * 60_000),
            ),
            ("2024-01-01T00:00:00+05", base - 5 * 3_600_000),
            (
                "2024-01-01T00:00:00.5+0530",
                base + 500 - (5 * 3_600_000 + 30 * 60_000),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(timestamp_to_millis(input), expected, "input={input}");
        }
    }

    #[test]
    fn rejects_invalid_fractions_and_malformed_offsets() {
        for invalid in [
            "2024-01-01T00:00:00.Z",
            "2024-01-01T00:00:00.abcZ",
            "2024-01-01T00:00:00+24:00",
            "2024-01-01T00:00:00+05:60",
            "2024-01-01T00:00:00+2530",
            "2024-01-01T00:00:00+053",
            "2024-01-01T00:00:00+0530Z",
            "2024-01-01T00:00:00+05:3",
            "2024-01-01T00:00:00+-05:00",
            "2024-01-01T00:00:00+0€",
            "2024-01-01T00:00:00-😀",
            "2024-01-01T00:00:00+05:€",
            "2024-01-01T00:00:00garbage",
        ] {
            assert_eq!(timestamp_to_millis(invalid), 0, "invalid={invalid}");
        }
    }
}
