use serde_json::Value;

use super::delete::PendingDelete;
use super::rename::{Rename, RenameTarget};
use super::status::{Status, StatusTone};
use super::{AgentsViewMode, Composer, DaemonClient, UiInput};
use crate::agents_view_forest::RowKind;
use crate::editor::{Editor, EditorEvent};
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};
use pa_types::daemon::{DaemonCommand, PromptInput, StreamingBehavior};
use pa_types::slash_commands::{
    is_session_slash_command_name, parse_slash_command, SlashCommandRegistry,
    SESSION_SLASH_COMMAND_NAMES,
};
use tokio::sync::mpsc;

pub(super) const VIEW_COMMAND_NAMES: [&str; 2] = ["name", "kill"];

const VIEW_COMMAND_DESCRIPTIONS: [(&str, &str, Option<&str>, bool); 2] = [
    ("name", "Set session display name", Some("<name>"), true),
    (
        "kill",
        "Stop this agent's runtime (session stays resumable)",
        None,
        false,
    ),
];

fn reply_autocomplete_provider(
    summary: &Value,
    fallback_cwd: &std::path::Path,
) -> Box<dyn crate::autocomplete::AutocompleteProvider + Send> {
    let registry = SlashCommandRegistry::builtin_cached();
    let mut commands: Vec<crate::autocomplete::SlashCommandEntry> = SESSION_SLASH_COMMAND_NAMES
        .iter()
        .filter_map(|name| registry.get(name))
        .map(|command| crate::autocomplete::SlashCommandEntry {
            name: command.name.to_string(),
            aliases: command.aliases.iter().map(ToString::to_string).collect(),
            description: Some(command.description.to_string()),
            argument_hint: command.argument_hint.map(str::to_string),
            takes_argument: command.takes_argument,
            source_tag: None,
        })
        .collect();
    for (name, description, argument_hint, takes_argument) in VIEW_COMMAND_DESCRIPTIONS {
        let builtin = registry.get(name);
        commands.push(crate::autocomplete::SlashCommandEntry {
            name: name.to_string(),
            aliases: builtin
                .map(|command| command.aliases.to_vec())
                .unwrap_or_default()
                .iter()
                .map(ToString::to_string)
                .collect(),
            description: Some(description.to_string()),
            argument_hint: argument_hint.map(str::to_string),
            takes_argument,
            source_tag: None,
        });
    }
    let base = summary
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
        .map_or_else(|| fallback_cwd.to_path_buf(), std::path::PathBuf::from);
    Box::new(crate::autocomplete::CombinedAutocompleteProvider::new(
        commands, base,
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ReplyTarget {
    pub(super) key: String,
    pub(super) summary: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Headline {
    Loading,
    Loaded(Option<String>),
}

pub(super) struct ReplyComposer {
    pub(super) target: ReplyTarget,
    pub(super) editor: Editor,
    pub(super) headline: Headline,
    pub(super) time: String,
    pub(super) in_flight: Option<String>,
}

impl ReplyComposer {
    pub(super) fn placeholder(&self) -> &'static str {
        if self.target.summary.get("activeSessionId").is_some() {
            "Write a reply to this agent"
        } else {
            "Write a prompt to resume this session"
        }
    }

    pub(super) fn header_line(&self, theme: &Theme) -> Line {
        let headline = match &self.headline {
            Headline::Loaded(Some(text)) => reply_headline(text).map_or_else(
                || theme.fg(ThemeColor::Dim, "No response yet".to_string()),
                Span::raw,
            ),
            Headline::Loaded(None) => theme.fg(ThemeColor::Dim, "No response yet".to_string()),
            Headline::Loading => theme.fg(ThemeColor::Dim, "Loading last response...".to_string()),
        };
        if self.time.is_empty() {
            vec![headline]
        } else {
            vec![
                theme.fg(ThemeColor::Warning, self.time.clone()),
                Span::raw(" ".to_string()),
                headline,
            ]
        }
    }
}

fn reply_headline(text: &str) -> Option<String> {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())
}

fn reply_key(summary: &Value) -> String {
    summary
        .get("activeSessionId")
        .and_then(Value::as_str)
        .or_else(|| summary.get("id").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ReplySent {
    pub(super) resumed: Option<Value>,
    pub(super) cwd_notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ReplyRequest {
    pub(super) key: String,
    pub(super) summary: Value,
    pub(super) text: String,
    pub(super) behavior: Option<StreamingBehavior>,
    pub(super) resume_config: Value,
    pub(super) cwd_notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct KillRequest {
    pub(super) key: String,
    pub(super) active_session_id: String,
}

impl AgentsViewMode {
    pub(super) fn reply_target(&self) -> Option<ReplyTarget> {
        let row = self
            .rows
            .get(self.selected)
            .filter(|row| row.kind == RowKind::Agent)?;
        if self
            .pending_delete
            .as_ref()
            .is_some_and(|pending| pending.identity == row.identity)
        {
            return None;
        }
        let summary = &row.summary;
        let active = summary
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let file = summary
            .get("sessionFile")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty());
        if active.is_none() && file.is_none() {
            return None;
        }
        Some(ReplyTarget {
            key: reply_key(summary),
            summary: summary.clone(),
        })
    }

    fn reply_armed_on(&self, key: &str) -> bool {
        matches!(&self.composer, Composer::Reply(reply) if reply.target.key == key)
    }

    pub(super) fn toggle_reply(&mut self) {
        let Some(target) = self.reply_target() else {
            return;
        };
        if self.reply_armed_on(&target.key) {
            self.disarm_reply();
            return;
        }
        self.arm_reply(target);
    }

    fn arm_reply(&mut self, target: ReplyTarget) {
        let mut editor = Editor::new();
        editor.set_keybindings(self.keybindings.clone());
        editor.set_autocomplete_provider(reply_autocomplete_provider(
            &target.summary,
            &self.options.cwd,
        ));
        let active = target
            .summary
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let headline = match &active {
            Some(_) => Headline::Loading,
            None => Headline::Loaded(
                target
                    .summary
                    .get("summary")
                    .or_else(|| target.summary.get("firstMessage"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ),
        };
        if let Some(active) = active {
            self.pending_headline = Some((target.key.clone(), active));
        }
        let time = crate::agents_view_state::relative_age(
            target
                .summary
                .get("modified")
                .or_else(|| target.summary.get("created"))
                .and_then(Value::as_str),
            crate::agents_view_state::now_ms(),
        );
        self.composer = Composer::Reply(Box::new(ReplyComposer {
            target,
            editor,
            headline,
            time,
            in_flight: None,
        }));
    }

    pub(super) fn disarm_reply(&mut self) {
        self.composer = Composer::Search;
        self.rebuild_rows();
    }

    pub(super) fn disarm_reply_off_selected(&mut self) {
        let on_target = match (&self.composer, self.rows.get(self.selected)) {
            (Composer::Reply(reply), Some(row)) => {
                row.kind == RowKind::Agent && reply_key(&row.summary) == reply.target.key
            }
            _ => false,
        };
        if !on_target && matches!(self.composer, Composer::Reply(_)) {
            self.disarm_reply();
        }
    }

    pub(super) fn current_reply_summary(&self, target: &ReplyTarget) -> Value {
        let identity = crate::agents_view_forest::summary_identity(&target.summary);
        if let Some(record) = self
            .records()
            .into_iter()
            .find(|record| record.identity == identity || record.aliases.contains(&identity))
        {
            return crate::agents_view_state::summary_for_record(&record);
        }
        let active = target
            .summary
            .get("activeSessionId")
            .and_then(Value::as_str);
        if let Some(summary) = active.and_then(|active| {
            self.roster
                .iter()
                .filter_map(|entry| entry.get("summary"))
                .find(|summary| {
                    summary.get("activeSessionId").and_then(Value::as_str) == Some(active)
                })
        }) {
            return summary.clone();
        }
        let mut summary = target.summary.clone();
        if summary.get("sessionFile").is_some() && summary.get("activeSessionId").is_some() {
            if let Some(object) = summary.as_object_mut() {
                object.remove("activeSessionId");
            }
            summary["lifecycle"] = serde_json::json!("archived");
            summary["activity"] = serde_json::json!("idle");
        }
        summary
    }

    pub(super) fn handle_reply_key(
        &mut self,
        mut reply: Box<ReplyComposer>,
        was_delete_armed: Option<PendingDelete>,
        key: &str,
    ) {
        if self.keybindings.matches(key, "app.clear") {
            self.disarm_reply();
            return;
        }
        let empty = reply.editor.get_text().is_empty();
        if empty {
            if self.keybindings.matches(key, "app.agents.rename") {
                self.enter_rename_mode();
                return;
            }
            if self.keybindings.matches(key, "app.agents.delete") {
                self.confirm_delete_for_selected(was_delete_armed);
                self.composer = Composer::Reply(reply);
                return;
            }
            if self.keybindings.matches(key, "app.agents.reply") {
                self.composer = Composer::Reply(reply);
                self.toggle_reply();
                return;
            }
            if self.keybindings.matches(key, "app.agents.program") {
                self.cycle_program_for_selected();
                self.composer = Composer::Reply(reply);
                return;
            }
        }
        if self.keybindings.matches(key, "app.message.followUp") {
            let text = reply.editor.get_expanded_text();
            if text.trim().is_empty() {
                self.composer = Composer::Reply(reply);
            } else {
                self.submit_reply(reply, text, Some(StreamingBehavior::FollowUp));
            }
            return;
        }
        if self.keybindings.matches(key, "app.agents.back") {
            self.disarm_reply();
            return;
        }
        if self.keybindings.matches(key, "app.input.clear") {
            self.disarm_reply();
            return;
        }
        if empty && self.keybindings.matches(key, "app.exit") {
            self.running = false;
            return;
        }
        reply.editor.handle_input(key);
        let submitted = reply
            .editor
            .take_events()
            .into_iter()
            .find_map(|event| match event {
                EditorEvent::Submitted(text) => Some(text),
                _ => None,
            });
        match submitted {
            Some(value) => self.submit_reply(reply, value, None),
            None => self.composer = Composer::Reply(reply),
        }
    }

    fn submit_reply(
        &mut self,
        mut reply: Box<ReplyComposer>,
        value: String,
        follow_up: Option<StreamingBehavior>,
    ) {
        let text = value.trim().to_string();
        if let Some((name, args)) = parse_view_command(&text) {
            if name == "name" {
                self.submit_name_command(&mut reply, &value, &args);
            } else {
                self.submit_kill_command(&mut reply, &value);
            }
            self.composer = Composer::Reply(reply);
            return;
        }
        if let Some(rejection) = reply_command_rejection(&text) {
            self.set_status_tone(&rejection, StatusTone::Warning);
            restore_reply_draft(&mut reply, &value);
            self.composer = Composer::Reply(reply);
            return;
        }
        if text.is_empty() {
            self.composer = Composer::Reply(reply);
            return;
        }
        reply.editor.set_text("");
        let key = reply.target.key.clone();
        let current = self.current_reply_summary(&reply.target);
        let behavior = follow_up.or_else(|| {
            (current.get("activeSessionId").is_some()
                && current.get("isStreaming").and_then(Value::as_bool) == Some(true))
            .then_some(StreamingBehavior::Steer)
        });
        let (resume_config, cwd_notice) = self.resume_config(&current);
        if current.get("activeSessionId").is_none() {
            self.set_status("Resuming session...");
        }
        reply.in_flight = Some(value);
        self.pending_reply = Some(ReplyRequest {
            key,
            summary: current,
            text,
            behavior,
            resume_config,
            cwd_notice,
        });
        self.composer = Composer::Reply(reply);
    }

    fn submit_name_command(&mut self, reply: &mut Box<ReplyComposer>, value: &str, args: &str) {
        let name = args.trim().to_string();
        if name.is_empty() {
            self.set_status_tone("Usage: /name <session name>", StatusTone::Warning);
            restore_reply_draft(reply, value);
            return;
        }
        let current = self.current_reply_summary(&reply.target);
        let Some(target) = rename_target_from_summary(&current) else {
            self.set_status_tone("This session cannot be renamed", StatusTone::Warning);
            restore_reply_draft(reply, value);
            return;
        };
        reply.in_flight = Some(value.to_string());
        self.set_status("Renaming agent...");
        self.pending_rename = Some(Rename { target, name });
    }

    fn submit_kill_command(&mut self, reply: &mut Box<ReplyComposer>, value: &str) {
        let current = self.current_reply_summary(&reply.target);
        let Some(active) = current
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            self.set_status_tone(
                "/kill needs a running agent; this session is inactive",
                StatusTone::Warning,
            );
            restore_reply_draft(reply, value);
            return;
        };
        reply.in_flight = Some(value.to_string());
        self.pending_kill = Some(KillRequest {
            key: reply.target.key.clone(),
            active_session_id: active.to_string(),
        });
    }

    fn resume_config(&self, summary: &Value) -> (Value, Option<String>) {
        let mut config = self.options.create_config.clone();
        let saved_cwd = summary
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty());
        let exists = saved_cwd.is_some_and(|cwd| std::path::Path::new(cwd).exists());
        let fallback = self.options.cwd.to_string_lossy().to_string();
        let notice = if saved_cwd.is_none_or(|_| exists) {
            None
        } else {
            Some(format!(
                "Original directory is missing ({}); opened in {fallback} instead.",
                saved_cwd.unwrap_or_default()
            ))
        };
        let override_cwd = notice.is_some().then_some(fallback);
        if let Some(override_cwd) = override_cwd {
            config["cwd"] = serde_json::json!(override_cwd);
        } else if let Some(object) = config.as_object_mut() {
            object.remove("cwd");
        }
        (config, notice)
    }

    pub(super) fn headline_result(&mut self, key: &str, result: Result<Option<String>, String>) {
        if !self.reply_armed_on(key) {
            return;
        }
        match result {
            Ok(text) => {
                if let Composer::Reply(reply) = &mut self.composer {
                    reply.headline = Headline::Loaded(text);
                }
            }
            Err(error) => {
                if let Composer::Reply(reply) = &mut self.composer {
                    reply.headline = Headline::Loaded(None);
                }
                self.set_status(&format!("Failed to load latest response: {error}"));
            }
        }
    }

    pub(super) fn reply_result(&mut self, key: &str, outcome: Result<ReplySent, String>) {
        match outcome {
            Ok(sent) => {
                self.actions.push("reply_sent");
                if let Some(notice) = sent.cwd_notice {
                    self.status = Some(Status::sticky(&notice));
                } else {
                    self.set_status("Reply sent");
                }
                if self.reply_in_flight(key) {
                    if let Some(resumed) = sent.resumed {
                        self.select_summary_row(&resumed);
                    }
                    if self.reply_editor_empty(key) {
                        self.disarm_reply();
                    }
                }
            }
            Err(error) => {
                self.set_status(&format!("Failed to send reply: {error}"));
                if self.reply_in_flight(key) && self.reply_editor_empty(key) {
                    self.restore_reply_draft(key);
                }
            }
        }
    }

    pub(super) fn kill_result(&mut self, key: &str, outcome: Result<(), String>) {
        match outcome {
            Ok(()) => {
                self.actions.push("killed");
                if self.reply_in_flight(key) {
                    self.disarm_reply();
                }
                self.set_status("Agent stopped");
            }
            Err(error) => {
                self.set_status(&format!("Failed to run /kill: {error}"));
                if self.reply_in_flight(key) && self.reply_editor_empty(key) {
                    self.restore_reply_draft(key);
                }
            }
        }
    }

    fn reply_in_flight(&self, key: &str) -> bool {
        matches!(&self.composer, Composer::Reply(reply)
            if reply.target.key == key && reply.in_flight.is_some())
    }

    fn reply_editor_empty(&self, key: &str) -> bool {
        matches!(&self.composer, Composer::Reply(reply)
            if reply.target.key == key && reply.editor.get_text().is_empty())
    }

    fn restore_reply_draft(&mut self, key: &str) {
        if let Composer::Reply(reply) = &mut self.composer {
            if reply.target.key == key && reply.editor.get_text().is_empty() {
                if let Some(draft) = reply.in_flight.take() {
                    reply.editor.set_text(&draft);
                }
            }
        }
    }

    fn select_summary_row(&mut self, summary: &Value) {
        let identity = crate::agents_view_forest::summary_identity(summary);
        if let Some(index) = self.rows.iter().position(|row| row.identity == identity) {
            self.selected = index;
            self.sync_selected_row_state();
        }
    }
}

fn restore_reply_draft(reply: &mut Box<ReplyComposer>, value: &str) {
    if reply.editor.get_text().is_empty() {
        reply.editor.set_text(value);
    }
}

fn parse_view_command(text: &str) -> Option<(String, String)> {
    let (typed, args) = parse_slash_command(text)?;
    let registry = SlashCommandRegistry::builtin_cached();
    let name = registry
        .resolve_name(&typed)
        .unwrap_or(typed.as_str())
        .to_string();
    VIEW_COMMAND_NAMES
        .contains(&name.as_str())
        .then_some((name, args))
}

fn reply_command_rejection(text: &str) -> Option<String> {
    let (typed, _args) = parse_slash_command(text)?;
    let registry = SlashCommandRegistry::builtin_cached();
    let name = registry
        .resolve_name(&typed)
        .unwrap_or(typed.as_str())
        .to_string();
    if is_session_slash_command_name(&name) {
        return None;
    }
    if VIEW_COMMAND_NAMES.contains(&name.as_str()) {
        return None;
    }
    if !registry.is_builtin(&typed) {
        return None;
    }
    Some(format!(
        "/{typed} is not available here; open the session to run it"
    ))
}

fn rename_target_from_summary(summary: &Value) -> Option<RenameTarget> {
    let active = summary
        .get("activeSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if let Some(active) = active {
        return Some(super::rename::RenameTarget::Live {
            active_session_id: active.to_string(),
        });
    }
    let file = summary
        .get("sessionFile")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())?;
    Some(super::rename::RenameTarget::Saved {
        session_path: file.to_string(),
    })
}

pub(super) fn spawn_headline_fetch(
    client: &DaemonClient,
    ui_tx: mpsc::UnboundedSender<UiInput>,
    key: String,
    active_session_id: String,
) {
    let client = client.clone();
    tokio::spawn(async move {
        let result = match client
            .request(DaemonCommand::GetLastAssistantText {
                id: None,
                active_session_id: active_session_id.clone(),
                rest: serde_json::Map::default(),
            })
            .await
        {
            Ok(response) if response.success => Ok(response
                .data
                .as_ref()
                .and_then(|data| data.get("text"))
                .cloned()
                .and_then(|text| text.as_str().map(str::to_string))),
            Ok(response) => Err(response
                .error
                .unwrap_or_else(|| "the command failed".into())),
            Err(error) => Err(format!("{error:#}")),
        };
        let _ = ui_tx.send(UiInput::HeadlineResult {
            key,
            result: match result {
                Ok(text) => Ok(text),
                Err(error) => Err(error),
            },
        });
    });
}

pub(super) fn spawn_reply_dispatch(
    client: &DaemonClient,
    ui_tx: mpsc::UnboundedSender<UiInput>,
    request: ReplyRequest,
) -> tokio::task::JoinHandle<()> {
    let client = client.clone();
    let key = request.key.clone();
    tokio::spawn(async move {
        let outcome = send_reply(client, &ui_tx, request).await;
        let _ = ui_tx.send(UiInput::ReplyResult { key, outcome });
    })
}

async fn send_reply(
    client: DaemonClient,
    ui_tx: &mpsc::UnboundedSender<UiInput>,
    request: ReplyRequest,
) -> Result<ReplySent, String> {
    let mut sent = ReplySent {
        resumed: None,
        cwd_notice: None,
    };
    let mut active_session_id = request
        .summary
        .get("activeSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if active_session_id.is_none() {
        let Some(session_path) = request
            .summary
            .get("sessionFile")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(str::to_string)
        else {
            return Err("Cannot resume a session without a saved session file".to_string());
        };
        let telemetry_disabled = request
            .resume_config
            .get("telemetryDisabled")
            .and_then(Value::as_bool)
            .filter(|disabled| *disabled)
            .map(|_| true);
        let client_env = {
            let env =
                pa_types::daemon::herdr_env::collect_client_env(|key| std::env::var(key).ok());
            (!env.is_empty()).then_some(env)
        };
        let created = client
            .request(DaemonCommand::Create {
                id: None,
                session_path: Some(session_path),
                continue_recent: None,
                no_session: None,
                name: None,
                config: Some(request.resume_config.clone()),
                telemetry_disabled,
                runtime_metadata: None,
                lifecycle: None,
                env: client_env,
                launch_env: None,
                rest: serde_json::Map::default(),
            })
            .await;
        let summary = match created {
            Ok(response) if response.success => response.data.unwrap_or(Value::Null),
            Ok(response) => {
                return Err(response
                    .error
                    .unwrap_or_else(|| "the command failed".into()))
            }
            Err(error) => return Err(format!("{error:#}")),
        };
        let Some(active) = summary
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            return Err("Daemon returned a session without an active session id".to_string());
        };
        sent.cwd_notice = request.cwd_notice.clone();
        sent.resumed = Some(summary);
        active_session_id = Some(active);
    }
    let _ = ui_tx.send(UiInput::ReplyProgress("Sending reply...".to_string()));
    let prompt = client
        .request(DaemonCommand::Prompt {
            id: None,
            active_session_id: active_session_id.unwrap_or_default(),
            message: request.text,
            input: PromptInput {
                content: None,
                images: None,
                streaming_behavior: request.behavior,
                queue_if_busy: None,
                expand_prompt_templates: None,
                source: None,
                agent_message_id: None,
                custom_message: None,
                queue_key: None,
                prefix_messages: None,
                admission_id: None,
                rlm_notice_nonce: None,
            },
            rest: serde_json::Map::default(),
        })
        .await;
    match prompt {
        Ok(response) if response.success => Ok(sent),
        Ok(response) => Err(response
            .error
            .unwrap_or_else(|| "the command failed".into())),
        Err(error) => Err(format!("{error:#}")),
    }
}

pub(super) fn spawn_kill_dispatch(
    client: &DaemonClient,
    ui_tx: mpsc::UnboundedSender<UiInput>,
    request: KillRequest,
) -> tokio::task::JoinHandle<()> {
    let client = client.clone();
    let key = request.key.clone();
    tokio::spawn(async move {
        let outcome = match client
            .request(DaemonCommand::Kill {
                id: None,
                active_session_id: request.active_session_id,
                rest: serde_json::Map::default(),
            })
            .await
        {
            Ok(response) if response.success => Ok(()),
            Ok(response)
                if response
                    .error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("Unknown active session:")) =>
            {
                Ok(())
            }
            Ok(response) => Err(response
                .error
                .unwrap_or_else(|| "the command failed".into())),
            Err(error) => Err(format!("{error:#}")),
        };
        let _ = ui_tx.send(UiInput::KillResult { key, outcome });
    })
}
