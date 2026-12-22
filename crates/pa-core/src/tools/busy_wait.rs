//! Busy-wait spin circuit-breaker.
//!
//! Eval transcripts showed runaway polling loops inside one assistant run:
//! thousands of consecutive `print('idle-a')` / `print('idle-b')` no-op
//! cells, hundreds of `rlm.inbox.read()` / `.done()` probe cells, and
//! hundreds of byte-identical `bash('ls /proc/<pid> ...')` re-issues. Each
//! cell burns a full model round trip while the real work runs on in the
//! background, so the loop only stops when the task's budget does.
//!
//! [`BusyWaitSpinDetector`] watches consecutive `python_repl` cells of one
//! run and acts on the streak, never on a single cell: a warning is
//! appended to the tool output after [`WARN_STREAK`] consecutive polling
//! cells, and the turn is force-ended through the same `terminate` path
//! `rlm.end_turn()` uses after [`END_STREAK`]. Both actions are
//! non-destructive — background cells and bash handles keep running and
//! their completion notices still wake the session.

/// Cells at or under this size are candidates for the polling classifier
/// and the identical-skeleton streak rule.
pub const MAX_POLLING_CELL_CHARS: usize = 240;

/// Consecutive polling cells before the warning is appended to the tool
/// output.
pub const WARN_STREAK: u32 = 4;

/// Consecutive polling cells before the turn is force-ended.
pub const END_STREAK: u32 = 6;

/// String literals at or under this length collapse in the normalized
/// skeleton (`print('idle-a')` and `print('idle-n30')` both become
/// `print(<str>)`). Longer literals stay verbatim so distinct real code
/// keeps distinct skeletons.
const SHORT_LITERAL_CHARS: usize = 32;

/// Constant bare `print(...)` string literals at or under this length count
/// as no-op prints (`print("wait")`, `print("dump running, will analyze when done")`).
const NO_OP_PRINT_LITERAL_CHARS: usize = 64;

/// The maximum number of lines a cell may span and still classify as a
/// polling cell.
const MAX_POLLING_CELL_LINES: usize = 8;

/// The warning appended to the `python_repl` output at [`WARN_STREAK`].
pub const SPIN_WARNING_MESSAGE: &str = "[harness warning] Detected 4 consecutive busy-wait polling cells. Stop polling and end your turn now with one short plain-text line; the harness will wake you automatically when background work finishes.";

/// The notice appended to the `python_repl` output when the turn is
/// force-ended at [`END_STREAK`].
pub const SPIN_END_TURN_MESSAGE: &str = "[harness notice] Ended turn automatically after 6 consecutive busy-wait polling cells. Background work continues running and will wake you when finished.";

/// The shared detector handle: the session engine keeps one for the
/// per-run reset while the ipython tool feeds it cells.
pub type BusyWaitSpinDetectorHandle = std::sync::Arc<std::sync::Mutex<BusyWaitSpinDetector>>;

#[must_use]
pub(crate) fn should_reset_spin_detector(event: &pa_agent::types::AgentEvent) -> bool {
    matches!(
        event,
        pa_agent::types::AgentEvent::MessageStart { message }
            if !matches!(message.role(), "assistant" | "toolResult")
    )
}

/// What the detector asks the caller to do after one observed cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpinAction {
    /// The cell changed nothing; keep watching.
    None,
    /// Append [`SPIN_WARNING_MESSAGE`] to this cell's tool output.
    Warn,
    /// Append [`SPIN_END_TURN_MESSAGE`] and end the turn cleanly (the
    /// `rlm.end_turn()` terminate path: background work is untouched).
    EndTurn,
}

/// Counts consecutive busy-wait polling cells of one assistant run.
///
/// The detector is pure state: the caller resets it when a new run starts
/// (every new user or notice turn) and feeds it each executed cell in
/// order. A substantive cell — a distinct edit, test run, or inspection —
/// resets the streak to zero immediately, so real coding never trips the
/// breaker.
#[derive(Debug, Default, Clone)]
pub struct BusyWaitSpinDetector {
    streak: u32,
    warned: bool,
    last_skeleton: Option<String>,
    last_status_outputs: std::collections::HashMap<String, String>,
}

impl BusyWaitSpinDetector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.streak = 0;
        self.warned = false;
        self.last_skeleton = None;
        self.last_status_outputs.clear();
    }

    pub fn observe(&mut self, code: &str, has_bg_work: bool) -> SpinAction {
        self.observe_with_output(code, "", has_bg_work)
    }

    pub fn observe_with_output(
        &mut self,
        code: &str,
        output: &str,
        has_bg_work: bool,
    ) -> SpinAction {
        self.observe_with_streams(code, output, "", has_bg_work)
    }

    pub fn observe_with_streams(
        &mut self,
        code: &str,
        stdout: &str,
        stderr: &str,
        has_bg_work: bool,
    ) -> SpinAction {
        let short = code.len() <= MAX_POLLING_CELL_CHARS;
        let skeleton = normalize_for_spin(code);
        let repeated_skeleton = short && self.last_skeleton.as_deref() == Some(skeleton.as_str());
        let trimmed_stdout = stdout.trim();
        let trimmed_stderr = stderr.trim();
        let combined_status_out = match (trimmed_stdout.is_empty(), trimmed_stderr.is_empty()) {
            (true, true) => String::new(),
            (false, true) => trimmed_stdout.to_string(),
            (true, false) => format!("stderr:{trimmed_stderr}"),
            (false, false) => format!("{trimmed_stdout}\nstderr:{trimmed_stderr}"),
        };

        let class = classify_cell(code);
        let mut real_inbox_delivery = false;
        let advances = match class {
            CellClass::Tier1NoOp => has_bg_work || repeated_skeleton,
            CellClass::Tier1Probe { has_inbox_read } => {
                if has_inbox_read {
                    let key = normalize_status_key(code);
                    let repeated_inbox_out = !trimmed_stdout.is_empty()
                        && self
                            .last_status_outputs
                            .get(&key)
                            .is_some_and(|prev| prev == trimmed_stdout);
                    if !trimmed_stdout.is_empty() {
                        self.last_status_outputs
                            .insert(key, trimmed_stdout.to_string());
                    }
                    if output_has_real_inbox_messages(trimmed_stdout, repeated_inbox_out) {
                        real_inbox_delivery = true;
                        false
                    } else {
                        has_bg_work || repeated_skeleton
                    }
                } else {
                    has_bg_work || repeated_skeleton
                }
            }
            CellClass::Tier2StatusCheck { has_inbox_read } => {
                if has_inbox_read && has_explicit_inbox_delivery_marker(trimmed_stdout) {
                    real_inbox_delivery = true;
                    false
                } else if has_bg_work {
                    let key = normalize_status_key(code);
                    let already_seen = self
                        .last_status_outputs
                        .get(&key)
                        .is_some_and(|prev| prev == &combined_status_out);
                    self.last_status_outputs.insert(key, combined_status_out);
                    already_seen
                } else {
                    false
                }
            }
            CellClass::Work => false,
        };

        if advances {
            self.streak += 1;
        } else {
            self.streak = 0;
            self.warned = false;
            if matches!(class, CellClass::Work) || real_inbox_delivery {
                self.last_status_outputs.clear();
            }
        }
        self.last_skeleton = Some(skeleton);
        if self.streak >= END_STREAK {
            self.reset();
            return SpinAction::EndTurn;
        }
        if self.streak == WARN_STREAK && !self.warned {
            self.warned = true;
            return SpinAction::Warn;
        }
        SpinAction::None
    }

    /// The current consecutive polling-cell count.
    #[must_use]
    pub fn streak(&self) -> u32 {
        self.streak
    }
}

/// Collapse a cell to a skeleton that survives cosmetic re-issues:
/// whitespace runs become one space, short string literals become
/// `<str>`, and alphanumeric runs containing a digit become `<n>`
/// (`print('idle-a')`, `print('idle-b')`, and `print('idle-n30')` all
/// normalize to `print(<str>)`; `task6.done()` and `task7.done()` both
/// normalize to `<n>.done()`).
#[must_use]
pub fn normalize_for_spin(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                let quote = c;
                let mut literal = String::new();
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '\\' {
                        literal.push('\\');
                        if let Some(escaped) = chars.next() {
                            literal.push(escaped);
                        }
                    } else if inner == quote {
                        closed = true;
                        break;
                    } else {
                        literal.push(inner);
                    }
                }
                if closed && literal.chars().count() <= SHORT_LITERAL_CHARS {
                    out.push_str("<str>");
                } else {
                    out.push(quote);
                    out.push_str(&literal);
                    if closed {
                        out.push(quote);
                    }
                }
            }
            c if c.is_alphanumeric() || c == '_' => {
                let mut word = String::new();
                word.push(c);
                while let Some(&next) = chars.peek() {
                    if next.is_alphanumeric() || next == '_' {
                        word.push(next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if word.chars().any(|c| c.is_ascii_digit()) {
                    out.push_str("<n>");
                } else {
                    out.push_str(&word);
                }
            }
            c if c.is_whitespace() => {
                while let Some(&next) = chars.peek() {
                    if next.is_whitespace() {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            _ => out.push(c),
        }
    }
    out.trim_end().to_string()
}

/// True when a short cell, with background work outstanding, only does
/// passive polling or a no-op: `pass` / `...`, bare literal `print(...)`,
/// inbox/liveness probes (`rlm.inbox.read()`, `.done()`, `.running`,
/// `.poll()`, `.tail(`), process peeks inside a real `bash(...)` call
/// (`ls /proc`, the `ps` command, `pgrep`), or sleeps (`time.sleep`,
/// `asyncio.sleep`). A cell doing real work — distinct code, edits, test
/// runs — never classifies as polling, even when it mentions a marker in
/// a string literal, a comment, or beside substantive statements.
#[cfg(test)]
#[must_use]
pub fn is_polling_cell(code: &str, has_bg_work: bool) -> bool {
    if !has_bg_work {
        return false;
    }
    is_idle_or_probe_cell(code)
}

/// The pure idle/probe classification shared by the polling classifier
/// (background work outstanding) and the identical-skeleton streak: a
/// short cell whose EVERY statement is a no-op (`pass`, `...`, bare
/// literal `print(...)`) or a liveness probe. A marker inside a string
/// literal or a comment is data, not a probe; a mixed cell — a probe
/// beside substantive work — is real work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellClass {
    Tier1NoOp,
    Tier1Probe { has_inbox_read: bool },
    Tier2StatusCheck { has_inbox_read: bool },
    Work,
}

#[cfg(test)]
fn is_idle_or_probe_cell(code: &str) -> bool {
    matches!(
        classify_cell(code),
        CellClass::Tier1NoOp | CellClass::Tier1Probe { .. }
    )
}

fn classify_cell(code: &str) -> CellClass {
    let trimmed = code.trim();
    if trimmed.len() > MAX_POLLING_CELL_CHARS || trimmed.lines().count() > MAX_POLLING_CELL_LINES {
        return CellClass::Work;
    }
    if trimmed.is_empty() {
        return CellClass::Tier1NoOp;
    }
    if has_mutating_python_call(trimmed) {
        return CellClass::Work;
    }
    let stmts = statements(trimmed);
    if stmts.is_empty() {
        return CellClass::Tier1NoOp;
    }

    let mut has_tier1_probe = false;
    let mut has_inbox_read = false;
    let mut has_tier2_status = false;
    let mut has_no_op = false;
    let mut all_no_op_or_import = true;

    for stmt in &stmts {
        if is_no_op_statement(stmt) {
            has_no_op = true;
            continue;
        }
        if is_import_statement(stmt) {
            continue;
        }
        all_no_op_or_import = false;
        if is_probe_statement(stmt) {
            has_tier1_probe = true;
            if blank_literals_and_comments(stmt).contains("rlm.inbox.read(") {
                has_inbox_read = true;
            }
            continue;
        }
        if is_tier2_status_statement(stmt) {
            has_tier2_status = true;
            continue;
        }
        if is_readonly_display_statement(stmt) {
            continue;
        }
        return CellClass::Work;
    }

    if all_no_op_or_import && has_no_op {
        return CellClass::Tier1NoOp;
    }
    if has_tier2_status {
        return CellClass::Tier2StatusCheck { has_inbox_read };
    }
    if has_tier1_probe {
        return CellClass::Tier1Probe { has_inbox_read };
    }
    CellClass::Work
}

fn has_mutating_python_call(code: &str) -> bool {
    const MUTATORS: [&str; 12] = [
        "edit(",
        "apply_patch(",
        ".write_text(",
        ".write_bytes(",
        ".write(",
        ".unlink(",
        ".mkdir(",
        "os.remove(",
        "shutil.",
        "rlm.spawn(",
        "rlm.delete_subagent(",
        "agent_message.send(",
    ];
    let blanked = blank_literals_and_comments(code);
    MUTATORS.iter().any(|m| blanked.contains(m))
}

fn is_import_statement(statement: &str) -> bool {
    let trimmed = statement.trim();
    trimmed.starts_with("import ") || trimmed.starts_with("from ") && trimmed.contains(" import ")
}

fn is_simple_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
}

const SAFE_DISPLAY_CALLS: [&str; 28] = [
    "print",
    "len",
    "str",
    "repr",
    "type",
    "bool",
    "int",
    "float",
    "sorted",
    "list",
    "dict",
    "tuple",
    "min",
    "max",
    "poll",
    "tail",
    "output",
    "get",
    "keys",
    "values",
    "items",
    "strip",
    "splitlines",
    "split",
    "join",
    "startswith",
    "endswith",
    "count",
];

fn fstring_interpolations_only_use_allowed_calls(expr: &str, extra_allowed: &[&str]) -> bool {
    let bytes = expr.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if byte == b'#' {
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            continue;
        }
        if !matches!(byte, b'\'' | b'"') {
            idx += 1;
            continue;
        }
        let mut prefix_start = idx;
        while prefix_start > 0 && bytes[prefix_start - 1].is_ascii_alphabetic() {
            prefix_start -= 1;
        }
        let prefix = &expr[prefix_start..idx];
        let is_fstring = !prefix.is_empty()
            && prefix.len() <= 2
            && (prefix_start == 0
                || !(bytes[prefix_start - 1].is_ascii_alphanumeric()
                    || bytes[prefix_start - 1] == b'_'))
            && prefix.bytes().any(|c| matches!(c, b'f' | b'F'));
        let is_raw = prefix.bytes().any(|c| matches!(c, b'r' | b'R'));
        let triple = idx + 2 < bytes.len() && bytes[idx + 1] == byte && bytes[idx + 2] == byte;
        let content_start = idx + if triple { 3 } else { 1 };
        let mut end = content_start;
        while end < bytes.len() {
            if !is_raw && bytes[end] == b'\\' && end + 1 < bytes.len() {
                end += 2;
                continue;
            }
            if triple {
                if end + 2 < bytes.len()
                    && bytes[end] == byte
                    && bytes[end + 1] == byte
                    && bytes[end + 2] == byte
                {
                    break;
                }
            } else if bytes[end] == byte {
                break;
            }
            end += 1;
        }
        if is_fstring {
            let inner = &expr[content_start..end.min(bytes.len())];
            let mut inner_idx = 0;
            let ib = inner.as_bytes();
            while inner_idx < ib.len() {
                if ib[inner_idx] == b'{' {
                    if inner_idx + 1 < ib.len() && ib[inner_idx + 1] == b'{' {
                        inner_idx += 2;
                        continue;
                    }
                    let expr_start = inner_idx + 1;
                    let mut depth = 1usize;
                    let mut slot_quote: Option<u8> = None;
                    inner_idx += 1;
                    while inner_idx < ib.len() && depth > 0 {
                        let ch = ib[inner_idx];
                        if let Some(q) = slot_quote {
                            if ch == b'\\' && inner_idx + 1 < ib.len() {
                                inner_idx += 2;
                                continue;
                            }
                            if ch == q {
                                slot_quote = None;
                            }
                        } else if matches!(ch, b'\'' | b'"') {
                            slot_quote = Some(ch);
                        } else if ch == b'{' {
                            depth += 1;
                        } else if ch == b'}' {
                            depth -= 1;
                        }
                        inner_idx += 1;
                    }
                    if depth > 0 || inner_idx <= expr_start {
                        return false;
                    }
                    let slot = &inner[expr_start..inner_idx - 1];
                    if !has_only_allowed_calls(slot, extra_allowed) {
                        return false;
                    }
                } else {
                    inner_idx += 1;
                }
            }
        }
        idx = end + if triple { 3 } else { 1 };
    }
    true
}

fn has_only_allowed_calls(expr: &str, extra_allowed: &[&str]) -> bool {
    if !fstring_interpolations_only_use_allowed_calls(expr, extra_allowed) {
        return false;
    }
    has_only_allowed_calls_inner(expr, extra_allowed)
}

fn has_only_allowed_calls_inner(expr: &str, extra_allowed: &[&str]) -> bool {
    let blanked = blank_literals_and_comments(expr);
    let bytes = blanked.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'(' {
            continue;
        }
        let mut end = idx;
        while end > 0 && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if end == 0 {
            continue;
        }
        if matches!(bytes[end - 1], b')' | b']') {
            return false;
        }
        let mut start = end;
        while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            start -= 1;
        }
        if start == end {
            continue;
        }
        let callee = &blanked[start..end];
        if matches!(
            callee,
            "if" | "elif" | "while" | "return" | "yield" | "assert" | "not" | "and" | "or" | "in"
        ) {
            continue;
        }
        if !SAFE_DISPLAY_CALLS.contains(&callee) && !extra_allowed.contains(&callee) {
            return false;
        }
    }
    true
}

fn has_only_readonly_display_calls(expr: &str) -> bool {
    has_only_allowed_calls(expr, &[])
}

fn is_readonly_display_statement(statement: &str) -> bool {
    let trimmed = statement.trim();
    if bash_command_literals(trimmed)
        .iter()
        .any(|command| has_mutating_shell_cmd(command))
    {
        return false;
    }
    if trimmed.starts_with("print(") && trimmed.ends_with(')') {
        return !has_mutating_python_call(trimmed) && has_only_readonly_display_calls(trimmed);
    }
    if let Some(after_for) = trimmed.strip_prefix("for ") {
        if let Some((header, body)) = after_for.split_once(':') {
            let Some((var, iter)) = header.split_once(" in ") else {
                return false;
            };
            if !is_simple_ident(var.trim()) || !is_simple_ident(iter.trim()) {
                return false;
            }
            let body = body.trim();
            if body.is_empty() {
                return true;
            }
            if body.starts_with("print(")
                && body.ends_with(')')
                && !has_mutating_python_call(body)
                && has_only_readonly_display_calls(body)
            {
                return true;
            }
        }
    }
    false
}

fn has_only_readonly_status_calls(statement: &str) -> bool {
    const EXTRA_STATUS_CALLS: [&str; 16] = [
        "open",
        "read",
        "readline",
        "readlines",
        "read_text",
        "exists",
        "getsize",
        "getmtime",
        "isfile",
        "stat",
        "glob",
        "listdir",
        "Path",
        "bash",
        "format",
        "sum",
    ];
    has_only_allowed_calls(statement, &EXTRA_STATUS_CALLS)
}

/// Returns `true` if `statement` is a Tier-2 read-only file/log/shell status
/// check with no mutating shell or Python calls.
fn is_tier2_status_statement(statement: &str) -> bool {
    const EXISTENCE_MARKERS: [&str; 8] = [
        "os.path.exists(",
        "os.path.getsize(",
        "os.path.getmtime(",
        "os.path.isfile(",
        ".exists()",
        ".stat()",
        "glob.glob(",
        "os.listdir(",
    ];
    let commands = bash_command_literals(statement);
    if commands
        .iter()
        .any(|cmd| has_mutating_shell_cmd(cmd) || !is_readonly_shell_status(cmd))
    {
        return false;
    }
    if !has_only_readonly_status_calls(statement) {
        return false;
    }
    let blanked = blank_literals_and_comments(statement);
    if EXISTENCE_MARKERS.iter().any(|m| blanked.contains(m)) {
        return true;
    }
    if blanked.contains("open(") && blanked.contains(".read(") {
        return true;
    }
    !commands.is_empty()
}

fn split_shell_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let bytes = command.as_bytes();
    let mut start = 0;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'#' && (i == start || bytes[i - 1].is_ascii_whitespace()) {
            segments.push(&command[start..i]);
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            start = i;
            continue;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if matches!(b, b';' | b'|' | b'&' | b'\n') {
            segments.push(&command[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    segments.push(&command[start..]);
    segments
}

fn segment_command_tokens(segment: &str) -> Vec<&str> {
    segment
        .split_whitespace()
        .skip_while(|tok| tok.contains('=') || *tok == "env" || *tok == "sudo")
        .collect()
}

fn is_readonly_git_segment(tokens: &[&str]) -> bool {
    let mut i = 1;
    while i < tokens.len() {
        let t = tokens[i];
        if t == "-C" || t == "-c" || t == "--git-dir" || t == "--work-tree" {
            i += 2;
        } else if t.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    let Some(subcmd) = tokens.get(i).copied() else {
        return false;
    };
    let rest = &tokens[i + 1..];
    if rest
        .iter()
        .any(|arg| *arg == "--output" || arg.starts_with("--output="))
    {
        return false;
    }
    match subcmd {
        "status" | "diff" | "log" | "rev-parse" | "show" => true,
        "branch" => {
            rest.is_empty()
                || rest.iter().all(|arg| {
                    matches!(
                        *arg,
                        "--show-current"
                            | "--list"
                            | "-a"
                            | "-r"
                            | "-v"
                            | "-vv"
                            | "--all"
                            | "--remotes"
                    )
                })
        }
        _ => false,
    }
}

fn is_readonly_gh_segment(tokens: &[&str]) -> bool {
    matches!(
        (tokens.get(1).copied(), tokens.get(2).copied()),
        (Some("status"), _)
            | (
                Some("pr" | "run" | "issue" | "release" | "workflow"),
                Some("view" | "list" | "checks" | "status" | "diff"),
            )
    )
}

fn has_mutating_shell_cmd(command: &str) -> bool {
    const MUTATING_CMDS: [&str; 22] = [
        "kill", "pkill", "killall", "rm", "mv", "cp", "cargo", "pytest", "unittest", "python",
        "python3", "uv", "npm", "make", "chmod", "chown", "touch", "mkdir", "sed", "tee", "curl",
        "wget",
    ];
    if command.contains('>') {
        return true;
    }
    for segment in split_shell_segments(command) {
        let tokens = segment_command_tokens(segment);
        let Some(cmd) = tokens.first().copied() else {
            continue;
        };
        let basename = cmd.rsplit('/').next().unwrap_or(cmd);
        if basename == "git" {
            if !is_readonly_git_segment(&tokens) {
                return true;
            }
            continue;
        }
        if basename == "gh" {
            if !is_readonly_gh_segment(&tokens) {
                return true;
            }
            continue;
        }
        if MUTATING_CMDS.contains(&basename) {
            return true;
        }
    }
    false
}

fn is_readonly_shell_status(command: &str) -> bool {
    const READONLY_CMDS: [&str; 9] = [
        "ls", "stat", "wc", "date", "test", "tail", "head", "cat", "grep",
    ];
    let mut saw_segment = false;
    for segment in split_shell_segments(command) {
        if segment.trim().is_empty() {
            continue;
        }
        saw_segment = true;
        let tokens = segment_command_tokens(segment);
        let Some(cmd) = tokens.first().copied() else {
            return false;
        };
        let basename = cmd.rsplit('/').next().unwrap_or(cmd);
        let ok = if basename == "git" {
            is_readonly_git_segment(&tokens)
        } else if basename == "gh" {
            is_readonly_gh_segment(&tokens)
        } else {
            READONLY_CMDS.contains(&basename) || is_passive_shell_peek_segment(segment)
        };
        if !ok {
            return false;
        }
    }
    saw_segment
}

fn is_empty_inbox_label(mut label: &str) -> bool {
    if let Some(rest) = label.strip_prefix('[') {
        if let Some((ts, after)) = rest.split_once(']') {
            if !ts.is_empty()
                && ts
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, ':' | '-' | 't' | 'z' | '.'))
            {
                label = after.trim_start();
            }
        }
    }
    matches!(
        label,
        "inbox"
            | "msgs"
            | "messages"
            | "checking inbox"
            | "inbox count"
            | "inbox status"
            | "inbox msgs"
            | "inbox messages"
            | "new messages"
            | "pending messages"
            | "unread messages"
    )
}

fn has_explicit_inbox_delivery_marker(trimmed_out: &str) -> bool {
    trimmed_out.contains("<harness_notice")
        || trimmed_out.contains("RLMInboxMessage(")
        || trimmed_out.contains("inbox_class=")
}

fn output_has_real_inbox_messages(trimmed_out: &str, repeated_out: bool) -> bool {
    if trimmed_out.is_empty() {
        return false;
    }
    if has_explicit_inbox_delivery_marker(trimmed_out) {
        return true;
    }
    if repeated_out {
        return false;
    }
    let normalized = trimmed_out.to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "[]" | "0" | "none" | "0 []" | "no messages" | "empty"
    ) {
        return false;
    }
    if !normalized.contains('\n') {
        if let Some((label, value)) = normalized
            .rsplit_once(':')
            .or_else(|| normalized.rsplit_once('='))
        {
            let value = value.trim();
            if is_empty_inbox_label(label.trim())
                && matches!(value, "0" | "[]" | "0 []" | "none" | "empty")
            {
                return false;
            }
        }
    }
    true
}

fn normalize_status_key(code: &str) -> String {
    code.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Split a cell into top-level statements: semicolons and newlines at
/// bracket depth zero (outside string literals and comments) end one
/// statement; continuation lines inside brackets and multi-line literals
/// stay with their statement. Comment text is dropped, so a comment-only
/// line yields no statement.
fn statements(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut depth: usize = 0;
    let mut chars = code.chars().peekable();
    let mut in_comment = false;
    while let Some(c) = chars.next() {
        if in_comment {
            if c == '\n' {
                in_comment = false;
                push_statement(&mut out, &mut current);
            }
            continue;
        }
        match c {
            '#' => in_comment = true,
            '\'' | '"' => {
                current.push(c);
                // Scan the whole literal (escape-aware, multi-line safe):
                // its contents are data, never statement structure.
                while let Some(inner) = chars.next() {
                    current.push(inner);
                    if inner == '\\' {
                        if let Some(escaped) = chars.next() {
                            current.push(escaped);
                        }
                        continue;
                    }
                    if inner == c {
                        break;
                    }
                }
            }
            '(' | '[' | '{' => {
                depth += 1;
                current.push(c);
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                current.push(c);
            }
            ';' if depth == 0 => push_statement(&mut out, &mut current),
            '\n' => {
                if depth == 0 {
                    push_statement(&mut out, &mut current);
                } else {
                    current.push(' ');
                }
            }
            _ => current.push(c),
        }
    }
    push_statement(&mut out, &mut current);
    out
}

fn push_statement(out: &mut Vec<String>, current: &mut String) {
    let statement = current.trim();
    if !statement.is_empty() {
        out.push(statement.to_string());
    }
    current.clear();
}

/// One statement that only probes liveness or output: an inbox read, a
/// `.done()` / `.running` / `.poll()` / `.tail(` check, an in-code sleep,
/// or a `bash(...)` call whose command only peeks at processes. The
/// Python-level markers must appear in executed code — never inside a
/// string literal or comment — and the shell peeks only inside a real
/// `bash(...)` call's command text, so `time.sleep(` in replacement text
/// or `ps` in a path reads as the work it is.
fn is_probe_statement(statement: &str) -> bool {
    const CODE_MARKERS: [&str; 7] = [
        "rlm.inbox.read(",
        ".done()",
        ".running",
        ".poll()",
        ".tail(",
        "time.sleep(",
        "asyncio.sleep(",
    ];
    let blanked = blank_literals_and_comments(statement);
    if CODE_MARKERS.iter().any(|marker| blanked.contains(marker)) {
        return true;
    }
    bash_command_literals(statement)
        .iter()
        .any(|command| contains_shell_peek(command))
}

/// The statement with string-literal contents and comments removed, so
/// marker matching only sees executed code. Literal delimiters stay, so
/// structure (`bash('...')`) remains visible.
fn blank_literals_and_comments(statement: &str) -> String {
    let mut out = String::with_capacity(statement.len());
    let mut chars = statement.chars().peekable();
    let mut in_comment = false;
    while let Some(c) = chars.next() {
        if in_comment {
            if c == '\n' {
                in_comment = false;
            }
            continue;
        }
        match c {
            '#' => in_comment = true,
            '\'' | '"' => {
                out.push(c);
                while let Some(inner) = chars.next() {
                    if inner == '\\' {
                        if let Some(escaped) = chars.next() {
                            let _ = escaped;
                        }
                        continue;
                    }
                    if inner == c {
                        out.push(c);
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// The string-literal arguments of the `bash(...)` calls in one
/// statement: the only place a shell peek (`ps`, `pgrep`, `ls /proc`)
/// counts as polling, since that text IS the command the shell runs.
fn bash_command_literals(statement: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let bytes = statement.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if statement.is_char_boundary(i)
            && statement[i..].starts_with("bash")
            && statement[i + 4..].starts_with('(')
        {
            // Only the call's own identifier: `xbash(` is not `bash(`.
            let before_is_word = i > 0
                && statement[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if !before_is_word {
                i = collect_bash_argument_literals(statement, i + 4, &mut commands);
                continue;
            }
        }
        i += 1;
    }
    commands
}

/// Collect the string literals inside one `bash(...)` call starting at
/// `open` (the index of `(`); returns the index just past the matching
/// close paren.
fn collect_bash_argument_literals(
    statement: &str,
    open: usize,
    commands: &mut Vec<String>,
) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    let bytes = statement.as_bytes();
    while i < bytes.len() {
        let c = bytes[i] as char;
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            '\'' | '"' => {
                let mut literal = String::new();
                let mut j = i + 1;
                while j < bytes.len() {
                    let inner = bytes[j] as char;
                    if inner == '\\' && j + 1 < bytes.len() {
                        literal.push(inner);
                        literal.push(bytes[j + 1] as char);
                        j += 2;
                        continue;
                    }
                    if inner == c {
                        break;
                    }
                    literal.push(inner);
                    j += 1;
                }
                commands.push(literal);
                i = j;
            }
            _ => {}
        }
        i += 1;
    }
    i
}

/// A shell command that only peeks at processes or sleeps: `ls /proc`,
/// `pgrep`, `sleep`, or `ps` as a whole word — guarded against mutating
/// commands (`pkill`, `kill`, `rm`, `git`, etc.).
fn is_passive_shell_peek_segment(segment: &str) -> bool {
    if segment.contains("ls /proc") {
        return true;
    }
    let tokens = segment_command_tokens(segment);
    let Some(cmd) = tokens.first().copied() else {
        return false;
    };
    let basename = cmd.rsplit('/').next().unwrap_or(cmd);
    matches!(basename, "ps" | "pgrep" | "sleep")
}

fn contains_shell_peek(command: &str) -> bool {
    if has_mutating_shell_cmd(command) {
        return false;
    }
    let mut saw_proc_peek = false;
    let mut saw_sleep = false;
    let mut saw_filter = false;
    for segment in split_shell_segments(command) {
        if segment.trim().is_empty() {
            continue;
        }
        let tokens = segment_command_tokens(segment);
        let Some(cmd) = tokens.first().copied() else {
            return false;
        };
        let basename = cmd.rsplit('/').next().unwrap_or(cmd);
        if segment.contains("ls /proc") || matches!(basename, "ps" | "pgrep") {
            saw_proc_peek = true;
        } else if basename == "sleep" {
            saw_sleep = true;
        } else if matches!(basename, "wc" | "grep" | "head" | "tail") {
            saw_filter = true;
        } else {
            return false;
        }
    }
    // `ps`/`pgrep`/`ls /proc` (with optional pipe filters) or pure `sleep` are Tier-1 peeks;
    // `sleep N; cat/tail/grep <file>` stays on Tier-2 so changing log output resets the streak.
    saw_proc_peek || (saw_sleep && !saw_filter)
}

/// The whole statement is a no-op: `pass`, `...`, or a bare literal
/// `print(...)` whose argument reads nothing.
fn is_no_op_statement(statement: &str) -> bool {
    if statement == "pass" || statement == "..." {
        return true;
    }
    if let Some(argument) = print_call_argument(statement) {
        return is_literal_print_argument(argument);
    }
    false
}

/// The argument text of a bare `print(...)` statement, or `None` when the
/// statement is anything else.
fn print_call_argument(statement: &str) -> Option<&str> {
    statement.strip_prefix("print(")?.strip_suffix(')')
}

/// A `print` argument that reads nothing: short string literals
/// (optionally f-prefixed) or numeric literals, possibly several
/// separated by top-level commas. Identifiers read state — even
/// digit-carrying ones like `result1` — so they are work.
fn is_literal_print_argument(argument: &str) -> bool {
    let argument = argument.trim();
    if argument.is_empty() {
        return true;
    }
    split_top_level_commas(argument)
        .iter()
        .all(|part| is_literal_value(part.trim()))
}

/// Split on commas outside string literals, so a literal containing a
/// comma stays one value.
fn split_top_level_commas(argument: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = argument.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                current.push(c);
                while let Some(inner) = chars.next() {
                    current.push(inner);
                    if inner == '\\' {
                        if let Some(escaped) = chars.next() {
                            current.push(escaped);
                        }
                        continue;
                    }
                    if inner == c {
                        break;
                    }
                }
            }
            ',' => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    parts.push(current);
    parts
}

/// One `print` argument value that reads nothing: a short string literal
/// (an f-string is rejected wholesale: its replacement fields are runtime
/// expressions that read state) or a bare numeric literal.
fn is_literal_value(value: &str) -> bool {
    if value.starts_with('f') || value.starts_with('F') {
        return false;
    }
    let body = value;
    if let Some(quote) = body.chars().next() {
        if (quote == '\'' || quote == '"') && body.ends_with(quote) && body.len() >= 2 {
            let inner = &body[1..body.len() - 1];
            return inner.chars().count() <= NO_OP_PRINT_LITERAL_CHARS
                && !has_unescaped_quote(inner, quote);
        }
    }
    !value.is_empty() && value.chars().all(|c| c.is_ascii_digit())
}

/// Whether the literal body contains the delimiter outside an escape.
fn has_unescaped_quote(inner: &str, quote: char) -> bool {
    let mut escaped = false;
    for c in inner.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions_for(codes: &[&str], has_bg_work: bool) -> Vec<SpinAction> {
        let mut detector = BusyWaitSpinDetector::new();
        codes
            .iter()
            .map(|code| detector.observe(code, has_bg_work))
            .collect()
    }

    #[test]
    fn normalize_collapses_idle_print_suffixes_to_one_skeleton() {
        assert_eq!(normalize_for_spin("print('idle-a')"), "print(<str>)");
        assert_eq!(normalize_for_spin("print('idle-b')"), "print(<str>)");
        assert_eq!(normalize_for_spin("print('idle-n30')"), "print(<str>)");
        assert_eq!(normalize_for_spin("print(\"idle-a\")"), "print(<str>)");
    }

    #[test]
    fn normalize_collapses_digit_suffixed_identifiers_and_numbers() {
        assert_eq!(normalize_for_spin("task6.done()"), "<n>.done()");
        assert_eq!(normalize_for_spin("task7.done()"), "<n>.done()");
        assert_eq!(normalize_for_spin("x1 = compute(2)"), "<n> = compute(<n>)");
        assert_eq!(normalize_for_spin("x2 = compute(3)"), "<n> = compute(<n>)");
    }

    #[test]
    fn normalize_keeps_long_literals_verbatim_and_collapses_whitespace() {
        let long = format!("print('{}')", "x".repeat(40));
        assert_eq!(normalize_for_spin(&long), long);
        assert_eq!(normalize_for_spin("print( 'a' )\n\n"), "print( <str> )");
    }

    #[test]
    fn is_polling_cell_requires_background_work_and_a_short_cell() {
        assert!(is_polling_cell("print('idle-a')", true));
        assert!(!is_polling_cell("print('idle-a')", false));
        assert!(is_polling_cell("pass", true));
        assert!(is_polling_cell("...", true));
        assert!(is_polling_cell("   ", true));
        assert!(!is_polling_cell(&"x".repeat(241), true));
    }

    #[test]
    fn is_polling_cell_classifies_the_probe_families() {
        assert!(is_polling_cell(
            "print(len(await rlm.inbox.read()), ... task6.done())",
            true
        ));
        assert!(is_polling_cell("await asyncio.sleep(5)", true));
        assert!(is_polling_cell("time.sleep(30)", true));
        assert!(is_polling_cell("h.poll()", true));
        assert!(is_polling_cell("print(h.running)", true));
        assert!(is_polling_cell("h.tail(10)", true));
        assert!(is_polling_cell("r = await bash('ps aux')", true));
        assert!(is_polling_cell("r = await bash('pgrep cargo')", true));
    }

    #[test]
    fn is_polling_cell_rejects_real_coding_cells() {
        assert!(!is_polling_cell("print(results.summary)", true));
        assert!(!is_polling_cell("df = load('data.csv')", true));
        assert!(!is_polling_cell(
            "await edit(path='a.py', old_str='x', new_str='y')",
            true
        ));
        // "steps " contains "ps " as a substring but is not the ps command.
        assert!(!is_polling_cell("steps = plan()", true));
    }

    #[test]
    fn idle_print_streak_warns_at_four_and_ends_turn_at_six() {
        let codes: Vec<String> = ["a", "b", "c", "d", "e", "n30", "g"]
            .iter()
            .map(|suffix| format!("print('idle-{suffix}')"))
            .collect();
        let refs: Vec<&str> = codes.iter().map(String::as_str).collect();
        let actions = actions_for(&refs, true);
        assert_eq!(actions[0], SpinAction::None);
        assert_eq!(actions[1], SpinAction::None);
        assert_eq!(actions[2], SpinAction::None);
        assert_eq!(actions[3], SpinAction::Warn);
        assert_eq!(actions[4], SpinAction::None);
        assert_eq!(actions[5], SpinAction::EndTurn);
        assert_eq!(actions[6], SpinAction::None);
    }

    #[test]
    fn inbox_probe_streak_warns_at_four_and_ends_turn_at_six() {
        let probe = "print(len(await rlm.inbox.read()), ... task6.done())";
        let actions = actions_for(&[probe; 7], true);
        assert_eq!(actions[3], SpinAction::Warn);
        assert_eq!(actions[5], SpinAction::EndTurn);
        assert_eq!(actions[6], SpinAction::None);
    }

    #[test]
    fn identical_command_streak_ends_turn_even_without_background_work() {
        let command = "rr = await bash('ls /proc/8263/fd | wc -l')";
        let actions = actions_for(&[command; 8], false);
        assert_eq!(actions[3], SpinAction::None);
        assert_eq!(actions[4], SpinAction::Warn);
        assert_eq!(actions[6], SpinAction::EndTurn);
        assert_eq!(actions[7], SpinAction::None);
    }

    #[test]
    fn differing_probe_names_still_count_through_the_skeleton() {
        let codes: Vec<String> = ["6", "7", "8", "9", "10", "11"]
            .iter()
            .map(|id| format!("print(len(await rlm.inbox.read()), ... task{id}.done())"))
            .collect();
        let refs: Vec<&str> = codes.iter().map(String::as_str).collect();
        let actions = actions_for(&refs, true);
        assert_eq!(actions[3], SpinAction::Warn);
        assert_eq!(actions[5], SpinAction::EndTurn);
    }

    #[test]
    fn ten_distinct_real_coding_cells_never_trip_the_breaker() {
        let real_cells = [
            "src = open('crates/pa-core/src/tools/ipython.rs').read()",
            "lines = src.split('\\n')",
            "print(len(lines))",
            "old = lines[270:296]",
            "counts = [len(line) for line in old]",
            "await edit(path='a.py', old_str='x', new_str='y')",
            "r = await bash('cargo build -p pa-core')",
            "print(r.exit_code)",
            "df = pd.read_csv('results.csv')",
            "print(df.shape)",
        ];
        let mut detector = BusyWaitSpinDetector::new();
        for code in real_cells {
            assert_eq!(detector.observe(code, true), SpinAction::None);
            assert_eq!(detector.streak(), 0);
        }
    }

    #[test]
    fn a_substantive_cell_resets_an_active_streak() {
        let mut detector = BusyWaitSpinDetector::new();
        assert_eq!(detector.observe("print('idle-a')", true), SpinAction::None);
        assert_eq!(detector.observe("print('idle-b')", true), SpinAction::None);
        assert_eq!(detector.observe("print('idle-c')", true), SpinAction::None);
        // Substantive: distinct real code resets the streak and the warning.
        assert_eq!(
            detector.observe("df = pd.read_csv('results.csv')", true),
            SpinAction::None
        );
        assert_eq!(detector.streak(), 0);
        assert_eq!(detector.observe("print('idle-d')", true), SpinAction::None);
        assert_eq!(detector.observe("print('idle-e')", true), SpinAction::None);
        assert_eq!(detector.observe("print('idle-f')", true), SpinAction::None);
        assert_eq!(detector.observe("print('idle-g')", true), SpinAction::Warn);
    }

    #[test]
    fn reset_clears_the_streak_for_a_new_turn() {
        let mut detector = BusyWaitSpinDetector::new();
        for _ in 0..5 {
            detector.observe("print('idle-a')", true);
        }
        detector.reset();
        assert_eq!(detector.streak(), 0);
        assert_eq!(detector.observe("print('idle-b')", true), SpinAction::None);
    }

    #[test]
    fn an_over_long_cell_never_counts_even_when_byte_identical() {
        let long_probe = format!("print('idle-{}')", "x".repeat(240));
        let actions = actions_for(&[long_probe.as_str(); 6], true);
        assert!(actions.iter().all(|action| *action == SpinAction::None));
    }

    #[test]
    fn a_multi_line_no_op_print_cell_classifies_as_polling() {
        assert!(is_polling_cell("print('idle-a')\nprint('idle-b')", true));
        assert!(is_polling_cell("pass\npass", true));
        assert!(is_polling_cell("print('a'); print(42)", true));
        // An f-string print is a runtime expression, never a no-op.
        assert!(!is_polling_cell("print(f'idle-{x}')", true));
        assert!(!is_polling_cell("print(len(a))\nprint(len(b))", true));
    }

    #[test]
    fn distinct_inspection_commands_never_count_as_identical_spin() {
        // Seven consecutive substantive inspection commands share the
        // `r = await bash(<str>)` skeleton but inspect distinct files:
        // none is a no-op or probe cell, so the identical-skeleton
        // fallback must not read them as spin — with or without
        // background work outstanding.
        let codes: Vec<String> = ["a", "b", "c", "d", "e", "f", "g"]
            .iter()
            .map(|name| format!("r = await bash('cat {name}.py')"))
            .collect();
        let refs: Vec<&str> = codes.iter().map(String::as_str).collect();
        for has_bg_work in [false, true] {
            let actions = actions_for(&refs, has_bg_work);
            assert!(
                actions.iter().all(|action| *action == SpinAction::None),
                "has_bg_work={has_bg_work}: {actions:?}"
            );
        }
    }

    #[test]
    fn markers_inside_literals_comments_and_mixed_cells_are_work() {
        // A marker inside replacement text, inside a path, or inside a
        // comment is data; a probe beside substantive statements is a
        // mixed cell. None of these classify as polling.
        assert!(!is_polling_cell(
            "await edit(path='a.py', old_str='time.sleep(1)', new_str='print(2)')",
            true
        ));
        assert!(!is_polling_cell(
            "src = open('scripts/ps_checker.py').read()",
            true
        ));
        assert!(!is_polling_cell(
            "# time.sleep(5), then check again\nresult = compute()",
            true
        ));
        assert!(!is_polling_cell(
            "time.sleep(5)\ndf = load('data.csv')",
            true
        ));
        assert!(!is_polling_cell(
            "df = load('data.csv'); time.sleep(5)",
            true
        ));
        assert!(!is_polling_cell("ps = fetch_status()", true));
        // The executed marker alone still classifies as a probe.
        assert!(is_polling_cell("time.sleep(5)", true));
        assert!(is_polling_cell("# just waiting\ntime.sleep(5)", true));
    }

    #[test]
    fn digit_identifiers_are_not_literal_print_arguments() {
        // `result1` and `item_2` are identifiers that read state, so
        // printing them is work; only real literals are no-op prints.
        assert!(!is_polling_cell("print(result1)", true));
        assert!(!is_polling_cell("print(item_2)", true));
        assert!(!is_polling_cell("print(result1, 'idle')", true));
        assert!(is_polling_cell("print(42)", true));
        assert!(is_polling_cell("print('idle-a')", true));
        assert!(is_polling_cell("print('a', 'b')", true));
        assert!(is_polling_cell("print('a,b')", true));
        // An escaped quote inside the literal keeps it a literal.
        assert!(is_polling_cell("print('it\\'s idle')", true));
    }

    #[test]
    fn fstring_print_arguments_are_runtime_expressions() {
        // A replacement field reads state, so an f-string print is work
        // even when the rest of the literal is constant: repeated state
        // inspections must not advance the spin detector.
        assert!(!is_polling_cell("print(f'{results.summary}')", true));
        assert!(!is_polling_cell("print(F'{results.summary}')", true));
        // A constant-output f-string is also treated as work (the
        // conservative direction: only unprefixed literals are no-ops).
        assert!(!is_polling_cell("print(f'idle-a')", true));
        assert!(is_polling_cell("print('idle-a')", true));
    }

    #[test]
    fn end_turn_consumes_streak_so_steered_probe_turn_can_run() {
        let mut detector = BusyWaitSpinDetector::new();
        for _ in 0..5 {
            detector.observe("print('idle-a')", true);
        }
        assert_eq!(
            detector.observe("print('idle-b')", true),
            SpinAction::EndTurn
        );
        assert_eq!(detector.streak(), 0);

        // Steered turns in the same run (e.g. <bash-done> notice or user steer)
        // naturally open with a probe cell and must not be force-ended immediately.
        assert_eq!(
            detector.observe("msgs = await rlm.inbox.read()", true),
            SpinAction::None
        );
        assert_eq!(detector.streak(), 1);
        assert_eq!(detector.observe("h.poll()", true), SpinAction::None);
        assert_eq!(detector.observe("h.tail(50)", true), SpinAction::None);
        assert_eq!(detector.observe("print('idle-c')", true), SpinAction::Warn);
        assert_eq!(detector.observe("print('idle-d')", true), SpinAction::None);
        assert_eq!(
            detector.observe("print('idle-e')", true),
            SpinAction::EndTurn
        );
        assert_eq!(detector.streak(), 0);
    }

    #[test]
    fn steered_message_start_clears_leftover_batch_streak_after_end_turn() {
        let mut detector = BusyWaitSpinDetector::new();
        for _ in 0..5 {
            detector.observe("print('idle-a')", true);
        }
        assert_eq!(
            detector.observe("print('idle-b')", true),
            SpinAction::EndTurn
        );
        // Simulate two leftover polling cells executing in the same tool batch after EndTurn.
        assert_eq!(detector.observe("h.poll()", true), SpinAction::None);
        assert_eq!(detector.observe("h.tail(50)", true), SpinAction::None);
        assert_eq!(detector.streak(), 2);

        let assistant_ev = pa_agent::types::AgentEvent::MessageStart {
            message: pa_agent::types::AgentMessage::Custom(pa_agent::types::CustomAgentMessage {
                role: "assistant".to_string(),
                payload: serde_json::json!({}),
            }),
        };
        let tool_result_ev = pa_agent::types::AgentEvent::MessageStart {
            message: pa_agent::types::AgentMessage::Custom(pa_agent::types::CustomAgentMessage {
                role: "toolResult".to_string(),
                payload: serde_json::json!({}),
            }),
        };
        assert!(!should_reset_spin_detector(&assistant_ev));
        assert!(!should_reset_spin_detector(&tool_result_ev));

        let steered_user_ev = pa_agent::types::AgentEvent::MessageStart {
            message: pa_agent::types::AgentMessage::Custom(pa_agent::types::CustomAgentMessage {
                role: "custom".to_string(),
                payload: serde_json::json!({ "customType": "async_bash_completion" }),
            }),
        };
        assert!(should_reset_spin_detector(&steered_user_ev));
        if should_reset_spin_detector(&steered_user_ev) {
            detector.reset();
        }
        assert_eq!(detector.streak(), 0);

        // The woken turn can run probes cleanly without premature Warn/EndTurn.
        assert_eq!(
            detector.observe("msgs = await rlm.inbox.read()", true),
            SpinAction::None
        );
        assert_eq!(detector.observe("h.poll()", true), SpinAction::None);
        assert_eq!(detector.observe("h.tail(50)", true), SpinAction::None);
    }

    #[test]
    fn catches_inbox_display_loop_and_resets_when_real_messages_arrive() {
        let mut detector = BusyWaitSpinDetector::new();
        let cell = "msgs = await rlm.inbox.read()\nfor m in msgs: print(m.text[:700])";
        assert_eq!(
            detector.observe_with_output(cell, "", true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(cell, "[]", true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(cell, "", true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(cell, "", true),
            SpinAction::Warn
        );
        assert_eq!(detector.streak(), 4);

        // Real inbox message arrival resets the streak immediately (zero FP).
        assert_eq!(
            detector.observe_with_output(
                cell,
                "<harness_notice kind=\"bash_completed\" pid=\"123\" exit_code=\"0\">done</harness_notice>",
                true
            ),
            SpinAction::None
        );
        assert_eq!(detector.streak(), 0);
    }

    #[test]
    fn catches_64_char_constant_wait_prints_and_poll_with_print_and_imports() {
        let mut detector = BusyWaitSpinDetector::new();
        assert_eq!(detector.observe("print(\"wait\")", true), SpinAction::None);
        assert_eq!(
            detector.observe("print(\"dump running, will analyze when done\")", true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe("job5.poll(); print('still going')", true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe("import os\nprint(os.path.exists('p1_dump.json'))", false),
            SpinAction::None
        );

        let mut d2 = BusyWaitSpinDetector::new();
        // First observation records the check; the 4th identical repeat warns.
        for _ in 0..4 {
            assert_eq!(
                d2.observe_with_output(
                    "import os\nprint(os.path.exists('p1_dump.json'))",
                    "False",
                    true
                ),
                SpinAction::None
            );
        }
        assert_eq!(
            d2.observe_with_output(
                "import os\nprint(os.path.exists('p1_dump.json'))",
                "False",
                true
            ),
            SpinAction::Warn
        );
        assert_eq!(
            d2.observe_with_output("job5.poll(); print('still going')", "", true),
            SpinAction::None
        );
        assert_eq!(
            d2.observe_with_output("print(\"dump running, will analyze when done\")", "", true),
            SpinAction::EndTurn
        );
    }

    #[test]
    fn tier2_repeated_ls_same_output_trips_while_mutating_shell_and_distinct_cats_never_trip() {
        // Repeated unchanged `ls -la p1_dump.json` trips at 4 (Warn) and 6 (EndTurn).
        let mut detector = BusyWaitSpinDetector::new();
        let ls_cell = "r = await bash('ls -la p1_dump.json'); print(r.output)";
        let same_out = "-rw-r--r-- 1 root root 1024 Dec 21 p1_dump.json";
        // First call records the baseline; repeats 2..=7 advance streak 1..=6.
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::None
        );
        assert_eq!(detector.streak(), 0);
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::Warn
        );
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::None
        );
        assert_eq!(
            detector.observe_with_output(ls_cell, same_out, true),
            SpinAction::EndTurn
        );

        // Mutating shell command containing `ps` (`pkill -f runner.py; ps`) NEVER matches!
        assert!(!is_polling_cell(
            "await bash('pkill -f runner.py; ps')",
            true
        ));
        let mut d_kill = BusyWaitSpinDetector::new();
        for _ in 0..6 {
            assert_eq!(
                d_kill.observe_with_output("await bash('pkill -f runner.py; ps')", "ok", true),
                SpinAction::None
            );
            assert_eq!(d_kill.streak(), 0);
        }

        // 1-3 deliberate asyncio.sleep calls NEVER warn (Seth 2026-12-10 directive).
        let mut d_sleep = BusyWaitSpinDetector::new();
        for _ in 0..3 {
            assert_eq!(
                d_sleep.observe_with_output("await asyncio.sleep(5)", "", true),
                SpinAction::None
            );
        }
        assert_eq!(d_sleep.streak(), 3);
    }

    #[test]
    fn sleep_in_file_path_is_not_classified_as_shell_sleep_probe() {
        let mut d = BusyWaitSpinDetector::default();
        for i in 0..8 {
            assert_eq!(
                d.observe_with_output(
                    "await bash('cat /tmp/sleep/results.log')",
                    &format!("line {i}"),
                    true,
                ),
                SpinAction::None
            );
        }
    }

    #[test]
    fn print_wrapping_mutating_shell_command_is_work_not_readonly_display() {
        let mut d = BusyWaitSpinDetector::default();
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output(
                    "await asyncio.sleep(1)\nprint(await bash('pytest'))",
                    "ok",
                    true
                ),
                SpinAction::None
            );
        }
    }

    #[test]
    fn distinct_existence_checks_returning_false_do_not_advance_streak() {
        let mut d = BusyWaitSpinDetector::default();
        for i in 0..8 {
            assert_eq!(
                d.observe_with_output(
                    &format!("os.path.exists('candidate_{i}.py')"),
                    "False",
                    true
                ),
                SpinAction::None
            );
        }
    }

    #[test]
    fn multiline_inbox_display_loop_and_import_preamble_noop_advance_streak() {
        let mut d = BusyWaitSpinDetector::default();
        let multiline_inbox =
            "msgs = await rlm.inbox.read()\nfor m in msgs:\n    print(m.text[:400])";
        for _ in 0..3 {
            assert_eq!(
                d.observe_with_output(multiline_inbox, "", true),
                SpinAction::None
            );
        }
        assert_eq!(
            d.observe_with_output(multiline_inbox, "", true),
            SpinAction::Warn
        );

        let mut d2 = BusyWaitSpinDetector::default();
        for _ in 0..3 {
            assert_eq!(
                d2.observe_with_output(
                    "import time\nprint('still waiting...')",
                    "still waiting...",
                    true
                ),
                SpinAction::None
            );
        }
        assert_eq!(
            d2.observe_with_output(
                "import time\nprint('still waiting...')",
                "still waiting...",
                true
            ),
            SpinAction::Warn
        );
    }

    #[test]
    fn existence_check_combined_with_mutating_bash_is_work_and_readonly_git_gh_poll_is_tier2() {
        let mut d = BusyWaitSpinDetector::default();
        let combined = "if not os.path.exists('out.txt'): await bash('rm -f out.tmp')";
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output(combined, "False", true),
                SpinAction::None
            );
        }

        let mut d2 = BusyWaitSpinDetector::default();
        let git_poll = "await bash('git status --short')";
        assert_eq!(
            d2.observe_with_output(git_poll, "M a.rs", true),
            SpinAction::None
        );
        for _ in 0..3 {
            assert_eq!(
                d2.observe_with_output(git_poll, "M a.rs", true),
                SpinAction::None
            );
        }
        assert_eq!(
            d2.observe_with_output(git_poll, "M a.rs", true),
            SpinAction::Warn
        );

        let mut d3 = BusyWaitSpinDetector::default();
        let gh_poll = "await bash('gh pr checks 123')";
        assert_eq!(
            d3.observe_with_output(gh_poll, "pending", true),
            SpinAction::None
        );
        for _ in 0..3 {
            assert_eq!(
                d3.observe_with_output(gh_poll, "pending", true),
                SpinAction::None
            );
        }
        assert_eq!(
            d3.observe_with_output(gh_poll, "pending", true),
            SpinAction::Warn
        );
    }

    #[test]
    fn repeated_empty_inbox_status_banner_still_advances_streak() {
        let mut d = BusyWaitSpinDetector::default();
        let poll = "msgs = await rlm.inbox.read()\nprint('checking inbox:', len(msgs), msgs)";
        for _ in 0..3 {
            assert_eq!(
                d.observe_with_output(poll, "checking inbox: 0 []", true),
                SpinAction::None
            );
        }
        assert_eq!(
            d.observe_with_output(poll, "checking inbox: 0 []", true),
            SpinAction::Warn
        );
    }

    #[test]
    fn compound_shell_with_unknown_script_and_mutating_git_flags_are_work() {
        let mut d = BusyWaitSpinDetector::default();
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output("await bash('cat status.txt; ./run-tests.sh')", "ok", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("await bash('git branch -D old-branch')", "Deleted", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("await bash('git diff --output=/tmp/a.patch')", "", true),
                SpinAction::None
            );
        }
    }

    #[test]
    fn print_with_arbitrary_side_effect_call_is_work_and_real_inbox_ending_in_zero_resets() {
        let mut d = BusyWaitSpinDetector::default();
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output("print(next(chunks))\njob.poll()", "chunk", true),
                SpinAction::None
            );
        }

        let mut d2 = BusyWaitSpinDetector::default();
        let poll = "msgs = await rlm.inbox.read()\nfor m in msgs:\n    print(m.text)";
        for _ in 0..3 {
            assert_eq!(d2.observe_with_output(poll, "", true), SpinAction::None);
        }
        // Real message text ending in `: 0` must reset the streak rather than trip Warn!
        assert_eq!(
            d2.observe_with_output(poll, "worker finished: 0", true),
            SpinAction::None
        );
        assert_eq!(d2.observe_with_output(poll, "", true), SpinAction::None);
    }

    #[test]
    fn mutating_open_read_and_inline_loop_with_call_iterable_are_work() {
        let mut d = BusyWaitSpinDetector::default();
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output("results.append(open('data.txt').read())", "", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output(
                    "for x in [next(chunks)]: print(x)\njob.poll()",
                    "chunk",
                    true
                ),
                SpinAction::None
            );
        }
    }

    #[test]
    fn quoted_shell_separators_stderr_and_real_inbox_body_behave_cleanly() {
        let mut d = BusyWaitSpinDetector::default();
        let grep_poll = "await bash(\"grep -E 'DONE|READY' /tmp/run.log\")";
        assert_eq!(d.observe_with_output(grep_poll, "", true), SpinAction::None);
        for _ in 0..3 {
            assert_eq!(d.observe_with_output(grep_poll, "", true), SpinAction::None);
        }
        assert_eq!(d.observe_with_output(grep_poll, "", true), SpinAction::Warn);

        let mut d2 = BusyWaitSpinDetector::default();
        let inbox_poll = "msgs = await rlm.inbox.read()\nprint(len(msgs))";
        for _ in 0..3 {
            assert_eq!(
                d2.observe_with_streams(inbox_poll, "0", "warning: slow", true),
                SpinAction::None
            );
        }
        assert_eq!(
            d2.observe_with_streams(inbox_poll, "0", "warning: slow", true),
            SpinAction::Warn
        );

        let mut d3 = BusyWaitSpinDetector::default();
        for _ in 0..3 {
            assert_eq!(
                d3.observe_with_streams(inbox_poll, "", "", true),
                SpinAction::None
            );
        }
        assert_eq!(
            d3.observe_with_streams(
                inbox_poll,
                "inbox worker finished build #42 with exit code: 0",
                "",
                true
            ),
            SpinAction::None
        );
        assert_eq!(
            d3.observe_with_streams(inbox_poll, "", "", true),
            SpinAction::None
        );
    }

    #[test]
    fn fstring_spaced_and_parenthesized_calls_and_compound_sleep_script_are_work() {
        let mut d = BusyWaitSpinDetector::default();
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output("print(f'{next(chunks)}')\njob.poll()", "a", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("print(next (chunks))\njob.poll()", "a", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("results.append (open('data.txt').read())", "", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("(results.append)(open('data.txt').read())", "", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("await bash('sleep 1; ./run-tests.sh')", "ok", true),
                SpinAction::None
            );
            assert_eq!(
                d.observe_with_output("await bash('# don\\'t skip\\nrm -f /tmp/out')", "", true),
                SpinAction::None
            );
        }
        let mut d2 = BusyWaitSpinDetector::default();
        for i in 0..8 {
            assert_eq!(
                d2.observe_with_output(
                    "await asyncio.sleep(1)\nprint(open('run.log').read())",
                    &format!("step {i}"),
                    true,
                ),
                SpinAction::None
            );
        }
    }

    #[test]
    fn unclosed_fstring_does_not_panic_and_alternating_tier2_status_resets() {
        let mut d = BusyWaitSpinDetector::default();
        assert_eq!(
            d.observe_with_output("print(f'{')", "", true),
            SpinAction::None
        );
        for _ in 0..8 {
            assert_eq!(
                d.observe_with_output(
                    "if not os.path.exists('out'): await bash('./run-tests.sh')",
                    "ok",
                    true
                ),
                SpinAction::None
            );
        }
        let mut d2 = BusyWaitSpinDetector::default();
        for i in 0..10 {
            let out = if i % 2 == 0 { "building" } else { "testing" };
            assert_eq!(
                d2.observe_with_output("await bash('cat /tmp/stage.txt')", out, true),
                SpinAction::None
            );
        }
    }
}
