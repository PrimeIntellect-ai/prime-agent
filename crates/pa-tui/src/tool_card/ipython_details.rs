//! Parsing of ipython execution `details` for the cell card: the
//! details record, the background-shell handle repr, literal shell
//! launches, the transcript reads, the inbox messages, and the
//! edit-confirmation and agent-message-receipt suppressions.

use pa_types::inbox_notice::{custom_type_for_inbox_class, INBOX_CLASS_AGENT_MESSAGE};
use serde_json::{json, Value};

use crate::chat::ChatEntry;

/// Parsed `details` of one ipython execution result. The parse borrows from the source
/// `Value`: cards render twice per frame (count + paint), and cloning the full stdout/stderr/
/// result strings and the diff and sent-agent-message arrays per call grew with the cell's
/// output size. `inbox_messages` keeps the raw array so the transcript rows decode lazily, only
/// on the paint path that actually renders them.
pub(crate) struct IpythonDetails<'a> {
    pub(crate) duration_ms: Option<f64>,
    pub(crate) status: Option<&'a str>,
    pub(crate) error_ename: Option<&'a str>,
    pub(crate) stdout: Option<&'a str>,
    pub(crate) stderr: Option<&'a str>,
    pub(crate) result: Option<&'a str>,
    pub(crate) background_output: Option<&'a str>,
    pub(crate) error: Option<IpythonError<'a>>,
    pub(crate) diffs: &'a [Value],
    pub(crate) sent_agent_messages: &'a [Value],
    pub(crate) bash_commands: Option<BashCommands<'a>>,
    pub(crate) transcript_reads: Vec<TranscriptRead<'a>>,
    /// The raw `inboxMessages` array; [`inbox_message_entries`] turns each entry into the
    /// transcript row it replaced, on the render path only.
    pub(crate) inbox_messages: &'a [Value],
}

pub(crate) struct IpythonError<'a> {
    pub(crate) ename: &'a str,
    pub(crate) evalue: &'a str,
    pub(crate) traceback: Vec<&'a str>,
}

/// The `bashCommands` details field: the first executed `bash()` command,
/// how many ran, and their summed non-blank line count.
pub(crate) struct BashCommands<'a> {
    pub(crate) first: &'a str,
    pub(crate) count: usize,
    pub(crate) lines: usize,
}

fn read_bash_commands(value: &Value) -> Option<BashCommands<'_>> {
    let record = value.as_object()?;
    Some(BashCommands {
        first: record.get("first")?.as_str()?,
        count: record
            .get("count")?
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())?,
        lines: record
            .get("lines")?
            .as_u64()
            .and_then(|lines| usize::try_from(lines).ok())?,
    })
}

/// One `transcriptReads` record: what one `rlm.session.messages` read returned.
pub(crate) struct TranscriptRead<'a> {
    returned: u64,
    first: Option<u64>,
    total: u64,
    roles: Vec<&'a str>,
    /// The family member whose transcript was read; `None` for the session's own.
    agent: Option<&'a str>,
}

impl<'a> TranscriptRead<'a> {
    fn parse(value: &'a Value) -> Option<TranscriptRead<'a>> {
        Some(TranscriptRead {
            returned: value.get("returned")?.as_u64()?,
            first: value.get("first").and_then(Value::as_u64),
            total: value.get("total")?.as_u64()?,
            roles: value
                .get("roles")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect(),
            agent: value.get("agent").and_then(Value::as_str),
        })
    }
}

/// The card row for a cell's reads: `read 5 messages (role user) #12–#16 of 17`
/// for one read, `read 13 messages in 3 reads` for several. Reads of one family
/// member's transcript name it: `read 10 messages from worker-a #0–#9 of 40`.
pub(crate) fn transcript_reads_summary(reads: &[TranscriptRead<'_>]) -> Option<String> {
    let plural =
        |count: u64, noun: &str| format!("{count} {noun}{}", if count == 1 { "" } else { "s" });
    let agent = reads.first()?.agent;
    let from = agent
        .filter(|_| reads.iter().all(|read| read.agent == agent))
        .map(|agent| format!(" from {agent}"))
        .unwrap_or_default();
    match reads {
        [read] => {
            let roles = (read.roles.as_slice() != ["*"])
                .then(|| format!(" (role {})", read.roles.join("|")));
            let range = read.first.filter(|_| read.returned > 0).map(|first| {
                let last = first + read.returned - 1;
                if first == last {
                    format!(" #{first}")
                } else {
                    format!(" #{first}\u{2013}#{last}")
                }
            });
            Some(format!(
                "read {}{from}{}{} of {}",
                plural(read.returned, "message"),
                roles.unwrap_or_default(),
                range.unwrap_or_default(),
                read.total
            ))
        }
        _ => Some(format!(
            "read {}{from} in {}",
            plural(reads.iter().map(|read| read.returned).sum(), "message"),
            plural(reads.len() as u64, "read")
        )),
    }
}

pub(crate) fn read_error_details(value: &Value) -> Option<IpythonError<'_>> {
    let record = value.as_object()?;
    let ename = record.get("ename")?.as_str()?;
    Some(IpythonError {
        ename,
        evalue: record
            .get("evalue")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        traceback: record
            .get("traceback")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default(),
    })
}

impl<'a> IpythonDetails<'a> {
    pub(crate) fn parse(details: &'a Value) -> IpythonDetails<'a> {
        let empty = IpythonDetails {
            duration_ms: None,
            status: None,
            error_ename: None,
            stdout: None,
            stderr: None,
            result: None,
            background_output: None,
            error: None,
            diffs: &[],
            sent_agent_messages: &[],
            bash_commands: None,
            transcript_reads: Vec::new(),
            inbox_messages: &[],
        };
        let Some(record) = details.as_object() else {
            return empty;
        };
        let error = record.get("error").and_then(read_error_details);
        let error_ename = error
            .as_ref()
            .map(|e| e.ename)
            .or_else(|| record.get("errorEname").and_then(Value::as_str));
        IpythonDetails {
            duration_ms: record.get("durationMs").and_then(Value::as_f64),
            status: record.get("status").and_then(Value::as_str),
            error_ename,
            stdout: record.get("stdout").and_then(Value::as_str),
            stderr: record.get("stderr").and_then(Value::as_str),
            result: record.get("result").and_then(Value::as_str),
            background_output: record.get("backgroundOutput").and_then(Value::as_str),
            error,
            diffs: record
                .get("diffs")
                .and_then(Value::as_array)
                .map_or(&[], Vec::as_slice),
            sent_agent_messages: record
                .get("sentAgentMessages")
                .and_then(Value::as_array)
                .map_or(&[], Vec::as_slice),
            bash_commands: record.get("bashCommands").and_then(read_bash_commands),
            transcript_reads: record
                .get("transcriptReads")
                .and_then(Value::as_array)
                .map(|reads| reads.iter().filter_map(TranscriptRead::parse).collect())
                .unwrap_or_default(),
            inbox_messages: record
                .get("inboxMessages")
                .and_then(Value::as_array)
                .map_or(&[], Vec::as_slice),
        }
    }
}

/// One `rlm.inbox.read` message as the custom row it replaced in the
/// transcript, decoded by the transcript's own dispatch. A class the
/// shared class table does not know renders the generic panel under its
/// class name. The decode runs on the paint path only: a card's count
/// pass walks [`IpythonDetails::inbox_messages`] raw, while the render
/// pass decodes each entry just-in-time.
pub(crate) fn inbox_message_entries(message: &Value) -> Vec<ChatEntry> {
    let class = message.get("class").and_then(Value::as_str).unwrap_or("");
    let text = message.get("text").and_then(Value::as_str).unwrap_or("");
    let mut details = message
        .get("meta")
        .filter(|meta| meta.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    // The agent-message row carries its body in the details.
    if class == INBOX_CLASS_AGENT_MESSAGE {
        details["message"] = json!(text);
    }
    let custom_type = custom_type_for_inbox_class(class).unwrap_or(class);
    crate::custom_message::inbox_read_entries(&json!({
        "role": "custom",
        "customType": custom_type,
        "content": text,
        "details": details,
        "display": true,
    }))
}

/// `formatDuration`: whole `ms` below a second, tenths above.
pub(crate) fn format_duration(duration_ms: f64) -> String {
    if duration_ms < 1000.0 {
        format!("{}ms", duration_ms.round())
    } else {
        format!("{:.1}s", duration_ms / 1000.0)
    }
}

/// Strip one layer of repr quotes so an `execute_result` string compares
/// cleanly (TS `stripReprQuotes`).
pub(crate) fn strip_repr_quotes(text: &str) -> &str {
    let trimmed = text.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

/// True when `text` is the edit skill's "Edited <path>" confirmation for one
/// of the cell's diffs (TS `isEditConfirmation`).
pub(crate) fn is_edit_confirmation(text: Option<&str>, diffs: &[Value]) -> bool {
    let Some(text) = text else {
        return false;
    };
    let stripped = strip_repr_quotes(text);
    diffs.iter().any(|diff| {
        diff.get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| stripped == format!("Edited {path}"))
    })
}

/// True when the cell is nothing but an `rlm.end_turn()` call: an optional
/// `await`, a trailing `;`, and `#` comments are allowed; any other statement
/// makes it a real cell.
pub(crate) fn is_end_turn_cell(code: &str) -> bool {
    let mut statements = code
        .lines()
        .map(|line| line.split_once('#').map_or(line, |(code, _)| code).trim())
        .filter(|line| !line.is_empty());
    let Some(statement) = statements.next() else {
        return false;
    };
    let call = statement.trim_end_matches(';').trim_end();
    let call = call
        .strip_prefix("await")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(call, str::trim_start);
    statements.next().is_none() && call == "rlm.end_turn()"
}

/// True when `text` is the `agent_message.send` receipt dict for one of
/// the sent messages already summarized above the output.
pub(crate) fn is_agent_message_receipt(text: Option<&str>, messages: &[Value]) -> bool {
    let Some(text) = text else {
        return false;
    };
    if messages.is_empty() {
        return false;
    }
    let stripped = strip_repr_quotes(text);
    messages.iter().any(|message| {
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            return false;
        };
        stripped.starts_with(&format!("{{'id': '{id}"))
            || stripped.starts_with(&format!("{{\"id\": \"{id}"))
    })
}

/// A background shell launched by the cell (TS `readBackgroundShellHandle`:
/// the result is a `<BashHandle pid=... running|exit_code=N command=...>`
/// repr).
pub(crate) struct BackgroundShell {
    pub(crate) exit_code: Option<i64>,
}

/// TS `readLiteralShellLaunch`: the cell is a single `bash('...')` call
/// (optionally assigned, optionally preceded by the rlm import).
pub(crate) fn literal_shell_command(code: &str) -> Option<String> {
    let launch: Vec<&str> = code
        .trim()
        .lines()
        .filter(|line| {
            !line.trim().is_empty() && !line.trim_start().starts_with("from rlm import bash")
        })
        .filter(|line| line.trim() != "import rlm")
        .collect();
    let source = launch.first()?.trim_end();
    let open = source.find('(')?;
    if !source.ends_with(')') {
        return None;
    }
    let head = &source[..open];
    let call = head.trim_end();
    // `(?:([A-Za-z_]\w*)\s*=\s*)?(?:rlm\.)?bash`
    let call_name = call.strip_suffix("bash")?;
    let call_name = call_name.strip_suffix(".rlm").unwrap_or(call_name);
    if !call_name.is_empty() {
        let trimmed = call_name.trim();
        let var = trimmed.strip_suffix('=').map(str::trim_end)?;
        if var.is_empty()
            || !var
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !var.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            return None;
        }
    }
    read_python_string(source[open + 1..source.len() - 1].trim())
}

/// A single-quoted or double-quoted python string literal body (TS
/// `readPythonString`).
pub(crate) fn read_python_string(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let quote = chars.next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push(chars.next()?);
            continue;
        }
        if c == quote {
            return Some(out);
        }
        out.push(c);
    }
    None
}

pub(crate) fn read_background_shell(code: &str, details: &Value) -> Option<BackgroundShell> {
    let result = details.get("result")?.as_str()?;
    let trimmed = result.trim();
    let rest = trimmed.strip_prefix("<BashHandle pid=")?;
    let (pid, rest) = rest.split_once(' ')?;
    if pid.parse::<u64>().ok()? == 0 {
        return None;
    }
    let (state, rest) = rest.split_once(' ')?;
    let exit_code = if state == "running" {
        None
    } else {
        let code = state.strip_prefix("exit_code=")?.parse::<i64>().ok()?;
        Some(code)
    };
    if !rest.starts_with("command=") || !rest.ends_with('>') {
        return None;
    }
    let command = read_python_string(&rest["command=".len()..rest.len() - 1])?;
    if literal_shell_command(code).as_deref() != Some(command.as_str()) {
        return None;
    }
    Some(BackgroundShell { exit_code })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_inbox_class_reads_back_as_a_dedicated_row() {
        // A class the table routes must never fall through to the
        // always-expanded generic panel inside the reading cell's card.
        for (class, _) in pa_types::inbox_notice::INBOX_CLASS_CUSTOM_TYPES {
            let entries = inbox_message_entries(&json!({
                "id": "inbox-1", "class": class, "arrivedAtMs": 1, "text": "body",
                "meta": { "id": "agentmsg_1" },
            }));
            assert!(
                !entries.is_empty()
                    && !entries
                        .iter()
                        .any(|entry| matches!(entry, ChatEntry::CustomPanel(_))),
                "{class}: {entries:?}"
            );
        }
    }

    /// The cell can emit any inbox-message display: a non-object `meta`
    /// decodes like a missing one instead of panicking the card.
    #[test]
    fn inbox_message_with_non_object_meta_decodes_like_a_missing_one() {
        let without_meta = serde_json::json!({ "class": "agent-message", "text": "Done." });
        let mut string_meta = without_meta.clone();
        string_meta["meta"] = serde_json::json!("oops");
        assert_eq!(
            inbox_message_entries(&string_meta),
            inbox_message_entries(&without_meta)
        );
    }
}
