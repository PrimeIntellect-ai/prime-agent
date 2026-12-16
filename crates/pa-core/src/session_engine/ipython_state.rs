//! The post-compaction kernel-state notice (`ipython_state`): the Python kernel survives
//! compaction with its namespace intact, so after every compaction that commits while a kernel
//! runs the session appends a hidden `ipython_state` row telling the model which names are
//! still defined and what pruning removed.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pa_agent::agent::Agent;
use pa_agent::types::AgentMessage;
use pa_types::session::CustomMessage;

use crate::kernel::provisioner::IpythonKernelProvisioner;
use crate::session::manager::SessionManager;

pub const IPYTHON_STATE_CUSTOM_TYPE: &str = "ipython_state";

/// A stuck kernel degrades the notice to the no-detail arm rather than
/// hanging the compaction.
pub const KERNEL_STATE_LISTING_TIMEOUT_MS: u64 = 5_000;

/// The kernel-state view the notice reads. Implementations never fail:
/// a missing or broken kernel reports `false`/`None`. Object-safe on
/// purpose (the session holds `Arc<dyn ...>`), hence boxed futures.
pub trait CompactionKernelProbe: Send + Sync {
    /// Whether a kernel has finished starting and is currently running.
    fn has_running_kernel(&self) -> bool;
    /// Remove variables above the per-variable snapshot limit; the
    /// pruned names, or `None` when no kernel/snapshot target exists.
    fn prune_oversized_variables(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>>;
    /// Live user-defined top-level names, or `None` on a failed listing.
    fn list_namespace_names(
        &self,
        signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>>;
}

/// Weak over the engine-owned provisioner: a strong edge here would
/// loop the ownership graph and keep a dropped session's kernel process
/// alive until process exit.
pub struct EngineOwnedProbe {
    provisioner: std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner>,
}

impl EngineOwnedProbe {
    #[must_use]
    pub fn new(
        provisioner: std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner>,
    ) -> Self {
        Self { provisioner }
    }

    fn owned(
        &self,
    ) -> Option<std::sync::Arc<crate::kernel::provisioner::IpythonKernelProvisioner>> {
        self.provisioner.upgrade()
    }
}

impl CompactionKernelProbe for EngineOwnedProbe {
    fn has_running_kernel(&self) -> bool {
        self.owned()
            .as_deref()
            .is_some_and(crate::kernel::provisioner::IpythonKernelProvisioner::has_running_kernel)
    }

    fn prune_oversized_variables(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        let owned = self.owned();
        Box::pin(async move {
            let owned = owned?;
            owned.prune_oversized_variables().await
        })
    }

    fn list_namespace_names(
        &self,
        signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        let owned = self.owned();
        Box::pin(async move {
            let owned = owned?;
            owned.list_namespace_names(signal).await
        })
    }
}

impl CompactionKernelProbe for crate::kernel::provisioner::IpythonKernelProvisioner {
    fn has_running_kernel(&self) -> bool {
        IpythonKernelProvisioner::has_running_kernel(self)
    }
    fn prune_oversized_variables(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        Box::pin(async move { IpythonKernelProvisioner::prune_oversized_variables(self).await })
    }
    fn list_namespace_names(
        &self,
        signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        Box::pin(async move { IpythonKernelProvisioner::list_namespace_names(self, signal).await })
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The most names one notice list spells out. The notice is a reminder that the namespace
/// survived, not an inventory: the model can list everything with `dir()` in the kernel. 200
/// covers ordinary sessions in full, so their notice stays byte-identical to the TS text.
const NOTICE_MAX_LISTED_NAMES: usize = 200;

/// The byte budget for one notice list (about 1k tokens). An uncapped list (273 KB with 14k
/// globals in discussion #3745) can outgrow what a compaction frees and pin the session in a
/// context-overflow loop.
const NOTICE_MAX_LIST_BYTES: usize = 4_096;

/// `names` (never empty) joined with `", "`, cut at [`NOTICE_MAX_LISTED_NAMES`] names or
/// [`NOTICE_MAX_LIST_BYTES`] bytes, whichever binds first, with a `+N more` suffix
/// counting the names left out. The first name is always listed.
fn capped_name_list(names: &[String]) -> String {
    let mut listed = String::new();
    let mut count = 0;
    for name in names.iter().take(NOTICE_MAX_LISTED_NAMES) {
        if count > 0 {
            if listed.len() + 2 + name.len() > NOTICE_MAX_LIST_BYTES {
                break;
            }
            listed.push_str(", ");
        }
        listed.push_str(name);
        count += 1;
    }
    match names.len() - count {
        0 => listed,
        omitted => format!("{listed}, +{omitted} more"),
    }
}

/// The notice text: the `[python-state]` header, the persistence statement, the pruning
/// disclosure, and the live-names detail. `names` is `None` on a failed listing. Both lists
/// are capped (see [`NOTICE_MAX_LIST_BYTES`]).
#[must_use]
pub fn notice_content(pruned: Option<&[String]>, names: Option<&[String]>) -> String {
    let detail = match names {
        None => String::new(),
        Some(names) if !names.is_empty() => {
            format!(
                " These names are still defined: {}.",
                capped_name_list(names)
            )
        }
        Some(_) => " You have not defined any names yet.".to_string(),
    };
    let pruned_detail = match pruned {
        Some(pruned) if !pruned.is_empty() => format!(
            " Variables above the per-variable snapshot limit were removed: {}.",
            capped_name_list(pruned)
        ),
        _ => String::new(),
    };
    format!(
        "[python-state]

Your Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available.{pruned_detail}{detail}"
    )
}

/// The durable notice row: display false, no details.
#[must_use]
pub fn notice_message(content: String) -> CustomMessage {
    CustomMessage {
        custom_type: IPYTHON_STATE_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(content),
        display: false,
        details: None,
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// Prune, list the live names under the listing timeout, and decide
/// whether the notice lands; `None` when no kernel is running or the
/// listing outlived the kernel.
pub async fn capture_notice_content(probe: &dyn CompactionKernelProbe) -> Option<String> {
    if !probe.has_running_kernel() {
        return None;
    }
    let pruned = probe.prune_oversized_variables().await;
    super::compaction_trace::trace(
        "compact.kernel_pruned",
        &serde_json::json!({
            "pruned": pruned.as_ref().map(std::vec::Vec::len),
        }),
    );
    let signal = crate::kernel::cancellation::AbortSignal::new();
    let timer = {
        let signal = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(
                KERNEL_STATE_LISTING_TIMEOUT_MS,
            ))
            .await;
            signal.abort();
        })
    };
    let names = probe.list_namespace_names(Some(signal)).await;
    timer.abort();
    super::compaction_trace::trace(
        "compact.kernel_listed",
        &serde_json::json!({
            "names": names.as_ref().map(std::vec::Vec::len),
        }),
    );
    if names.is_none() && !probe.has_running_kernel() {
        return None;
    }
    Some(notice_content(pruned.as_deref(), names.as_deref()))
}

/// Append the notice everywhere it belongs: the durable row first, then the live loop
/// context (before a trailing error assistant turn, so the notice precedes the failure it
/// explains), and the row returned for the surfaces to broadcast. `None` when nothing landed.
/// The new notice replaces any older one in the live context, as the built context keeps only
/// the newest copy (discussion #3745).
///
/// # Errors
///
/// Returns the underlying I/O error when the durable notice row cannot be appended; a
/// session with no running kernel returns `Ok(None)` without touching the disk.
pub async fn sync_after_compaction(
    probe: &dyn CompactionKernelProbe,
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
    agent: &Arc<Agent>,
) -> std::io::Result<Option<CustomMessage>> {
    let Some(content) = capture_notice_content(probe).await else {
        return Ok(None);
    };
    let row = notice_message(content);
    {
        let mut session = session.lock().await;
        session.append_custom_message(
            &row.custom_type,
            row.content.clone(),
            row.display,
            row.details.clone(),
        )?;
    }
    let Some(loop_message) = crate::session_engine::session_message_to_loop(
        &pa_types::session::AgentMessage::Custom(row.clone()),
    ) else {
        return Ok(Some(row));
    };
    let state = agent.state().await;
    let mut messages = state.messages;
    messages.retain(|message| {
        !matches!(
            message,
            AgentMessage::Custom(custom)
                if custom.payload.get("customType").and_then(serde_json::Value::as_str)
                    == Some(IPYTHON_STATE_CUSTOM_TYPE)
        )
    });
    let insert_before_error = matches!(
        messages.last(),
        Some(AgentMessage::Standard(pa_agent::types::Message::Assistant(assistant)))
            if assistant.stop_reason == pa_agent::types::StopReason::Error
    );
    if insert_before_error {
        messages.insert(messages.len() - 1, loop_message);
    } else {
        messages.push(loop_message);
    }
    agent.set_messages(messages).await;
    Ok(Some(row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_types::session::AgentMessage as SessionAgentMessage;

    /// A scripted kernel probe.
    struct ScriptedProbe {
        running: std::sync::atomic::AtomicBool,
        pruned: Option<Vec<String>>,
        names: Option<Vec<String>>,
        /// `None` keeps reporting `running` on the post-listing recheck.
        stopped_during_listing: bool,
    }

    impl ScriptedProbe {
        fn running(pruned: Option<Vec<String>>, names: Option<Vec<String>>) -> Self {
            Self {
                running: std::sync::atomic::AtomicBool::new(true),
                pruned,
                names,
                stopped_during_listing: false,
            }
        }
        fn idle() -> Self {
            Self {
                running: std::sync::atomic::AtomicBool::new(false),
                pruned: None,
                names: None,
                stopped_during_listing: false,
            }
        }
    }

    impl CompactionKernelProbe for ScriptedProbe {
        fn has_running_kernel(&self) -> bool {
            self.running.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn prune_oversized_variables(
            &self,
        ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
            let pruned = self.pruned.clone();
            Box::pin(async move { pruned })
        }
        fn list_namespace_names(
            &self,
            _signal: Option<crate::kernel::cancellation::AbortSignal>,
        ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
            if self.stopped_during_listing {
                self.running
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
            let names = self.names.clone();
            Box::pin(async move { names })
        }
    }

    #[test]
    fn notice_content_matches_the_ts_text() {
        // The full TS text: prune disclosure first, then the
        // live-names detail.
        assert_eq!(
            notice_content(
                Some(&["large_text".to_string()]),
                Some(&["small_value".to_string()]),
            ),
            "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. Variables above the per-variable snapshot limit were removed: large_text. These names are still defined: small_value."
        );
        assert_eq!(
            notice_content(None, Some(&[])),
            "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. You have not defined any names yet."
        );
        assert_eq!(
            notice_content(Some(&["large_text".to_string()]), None),
            "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. Variables above the per-variable snapshot limit were removed: large_text."
        );
        assert_eq!(
            notice_content(None, Some(&["alpha".to_string(), "beta".to_string()])),
            "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. These names are still defined: alpha, beta."
        );
        assert!(notice_content(Some(&[]), Some(&["v".to_string()]))
            .contains("still available. These names"));
    }

    /// Discussion #3745: 14k globals made a 273 KB notice. The count cap binds for short
    /// names, the byte cap for long ones, and both end with the omitted count.
    #[test]
    fn notice_lists_stay_under_the_cap_for_a_huge_name_set() {
        let header = "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available.";
        let short: Vec<String> = (0..500).map(|index| format!("v{index}")).collect();
        assert_eq!(
            notice_content(None, Some(&short)),
            format!(
                "{header} These names are still defined: {}, +300 more.",
                short[..200].join(", ")
            )
        );
        // 40-byte names: 97 of them take 97 * 42 - 2 = 4072 bytes, a 98th would pass 4096.
        let long: Vec<String> = (0..14_300)
            .map(|index| format!("column_{index:033}"))
            .collect();
        assert!(long.iter().all(|name| name.len() == 40));
        let content = notice_content(Some(&long), Some(&long));
        let list = format!("{}, +14203 more", long[..97].join(", "));
        assert_eq!(
            content,
            format!(
                "{header} Variables above the per-variable snapshot limit were removed: {list}. These names are still defined: {list}."
            )
        );
    }

    #[test]
    fn notice_row_is_display_false_without_details() {
        let row = notice_message(notice_content(None, Some(&["v".to_string()])));
        assert_eq!(row.custom_type, IPYTHON_STATE_CUSTOM_TYPE);
        assert!(!row.display);
        assert_eq!(row.details, None);
        let wire = serde_json::to_value(SessionAgentMessage::Custom(row)).unwrap();
        assert_eq!(wire["role"], "custom");
        assert_eq!(wire["customType"], "ipython_state");
        assert_eq!(wire["display"], false);
        assert!(wire.get("details").is_none());
        assert_eq!(
            wire["content"],
            "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. These names are still defined: v."
        );
    }

    #[tokio::test]
    async fn capture_guards_match_ts() {
        let idle = ScriptedProbe::idle();
        assert_eq!(capture_notice_content(&idle).await, None);
        let stopped = ScriptedProbe {
            names: None,
            stopped_during_listing: true,
            ..ScriptedProbe::running(None, None)
        };
        assert_eq!(capture_notice_content(&stopped).await, None);
        let listing_failed = ScriptedProbe::running(None, None);
        let content = capture_notice_content(&listing_failed).await;
        assert_eq!(
            content,
            Some(
                "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available."
                    .to_string()
            )
        );
    }

    // AgentSession-level flow: the append point, the live context, and the back-to-back
    // second `/compact` (the #227-documented TS behavior).

    use crate::session_engine::compact_session::{CompactOutcome, CompactSkip};
    use crate::session_engine::AgentSession;
    use pa_agent::agent::AgentOptions;
    use pa_types::ai::UserContent;
    use pa_types::session::FileEntry;

    /// The faux provider with scripted summarizer responses. The faux seam
    /// is process-global, so every registration unregisters on drop.
    fn faux_registration(
        responses: Vec<pa_ai::faux::FauxResponseStep>,
    ) -> pa_ai::faux::FauxProviderRegistration {
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                models: Some(vec![pa_ai::faux::FauxModelDefinition {
                    id: "ipython-state-m".to_string(),
                    name: Some("Notice Model".to_string()),
                    reasoning: Some(false),
                    input: Some(vec![pa_types::ai::ModelInput::Text]),
                    cost: None,
                    context_window: Some(100_000),
                    max_tokens: Some(256),
                }]),
                ..Default::default()
            });
        registration.set_responses(responses);
        registration
    }

    /// A factory step that records each request text and answers with one
    /// scripted summary.
    fn recording_step(
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        response: &'static str,
    ) -> pa_ai::faux::FauxResponseStep {
        pa_ai::faux::FauxResponseStep::Factory(std::sync::Arc::new(
            move |context: &pa_types::ai::Context,
                  _options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  _model: &pa_types::ai::Model| {
                let text = context
                    .messages
                    .iter()
                    .map(|message| match message {
                        pa_types::ai::Message::User(user) => user.content.text(),
                        pa_types::ai::Message::Assistant(assistant) => assistant
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                pa_types::ai::AssistantContentBlock::Text(t) => {
                                    Some(t.text.as_str())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                        pa_types::ai::Message::ToolResult(result) => result
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                pa_types::ai::UserContentBlock::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                seen.lock().unwrap().push(text);
                Ok(pa_ai::faux::faux_assistant_text_message(
                    response,
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ))
    }

    fn user_turn(text: &str) -> SessionAgentMessage {
        SessionAgentMessage::User(pa_types::ai::UserMessage {
            content: UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    /// A session with three user turns and a kernel probe bound.
    async fn session_with_probe(probe: ScriptedProbe) -> (AgentSession, std::sync::Arc<Agent>) {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(tmp.path());
        for text in ["turn zero", "turn one", "turn two"] {
            session.append_message(user_turn(text)).unwrap();
        }
        let agent = std::sync::Arc::new(Agent::new(AgentOptions::default()));
        let mut engine = AgentSession::new(agent.clone(), session, Vec::new())
            .await
            .unwrap();
        engine.set_compaction_settings(crate::session_engine::compaction::CompactionSettings {
            keep_recent_tokens: 2,
            ..Default::default()
        });
        engine.set_kernel_state_probe(Some(std::sync::Arc::new(probe)));
        (engine, agent)
    }

    async fn compact_once(
        engine: &AgentSession,
        model: &pa_types::ai::Model,
    ) -> anyhow::Result<CompactOutcome> {
        engine.compact(None, model, None, None).await
    }

    #[tokio::test]
    async fn compaction_with_a_running_kernel_appends_the_notice_after_the_entry() {
        let registration = faux_registration(vec![pa_ai::faux::FauxResponseStep::Message(
            pa_ai::faux::faux_assistant_text_message(
                "the compaction summary",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ),
        )]);
        let model = registration.get_model();
        let (engine, agent) = session_with_probe(ScriptedProbe::running(
            Some(vec!["large_text".to_string()]),
            Some(vec!["small_value".to_string()]),
        ))
        .await;
        let outcome = compact_once(&engine, &model).await.unwrap();
        let CompactOutcome::Ran(run) = outcome else {
            panic!("expected the compaction to run");
        };
        let row = run.ipython_state.expect("the notice row rides the run");
        assert_eq!(row.custom_type, IPYTHON_STATE_CUSTOM_TYPE);
        assert_eq!(
            row.content.text(),
            "[python-state]\n\nYour Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. Variables above the per-variable snapshot limit were removed: large_text. These names are still defined: small_value."
        );
        let entries = engine.entries().await;
        let last = entries.last().expect("entries");
        assert!(matches!(
            last,
            FileEntry::CustomMessage { payload, .. }
                if payload.custom_type == IPYTHON_STATE_CUSTOM_TYPE
                    && !payload.display
                    && payload.details.is_none()
        ));
        let compaction_index = entries
            .iter()
            .rposition(|entry| matches!(entry, FileEntry::Compaction { .. }))
            .expect("compaction entry");
        assert_eq!(
            entries[compaction_index + 1].id(),
            last.id(),
            "the notice follows the compaction entry"
        );
        let state = agent.state().await;
        assert!(matches!(
            state.messages.last(),
            Some(AgentMessage::Custom(_))
        ));
        registration.unregister();
    }

    /// THE #227 residue: the notice row keeps the branch from ending on
    /// the compaction row, so back-to-back `/compact` RUNS again (every
    /// time); a session without a kernel keeps the "Already compacted" skip.
    #[tokio::test]
    async fn back_to_back_compact_runs_again_with_a_running_kernel() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
        let registration = faux_registration(vec![
            recording_step(seen.clone(), "the first compaction summary"),
            recording_step(seen.clone(), "the second compaction summary"),
            recording_step(seen.clone(), "the third compaction summary"),
        ]);
        let model = registration.get_model();
        let probe = ScriptedProbe::running(None, Some(vec!["v".to_string()]));
        let (engine, _agent) = session_with_probe(probe).await;
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(matches!(outcome, CompactOutcome::Ran(_)));
        // Nothing in between: RUNS (update mode).
        let outcome = compact_once(&engine, &model).await.unwrap();
        let CompactOutcome::Ran(second) = outcome else {
            panic!("expected the back-to-back compaction to run again");
        };
        assert_eq!(second.result.summary, "the second compaction summary");
        // The second summary is the update-mode merge of the first.
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("Create a structured context checkpoint summary"));
        assert!(requests[1].contains("NEW conversation messages to incorporate"));
        assert!(requests[1]
            .contains("<previous-summary>\nthe first compaction summary\n</previous-summary>"));
        assert!(second.ipython_state.is_some());
        let entries = engine.entries().await;
        let mut tail = entries.iter().rev();
        assert!(matches!(
            tail.next(),
            Some(FileEntry::CustomMessage { payload, .. })
                if payload.custom_type == IPYTHON_STATE_CUSTOM_TYPE
        ));
        assert!(matches!(tail.next(), Some(FileEntry::Compaction { .. })));
        // A third back-to-back run still runs.
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(matches!(outcome, CompactOutcome::Ran(_)));
        registration.unregister();
    }

    /// The empty-reply recovery's post-compaction drop (PR #4466 review):
    /// the failed reply settles with a clean `Stop`, so the kernel notice
    /// lands AFTER it in the rebuilt live context — the drop must remove
    /// the reply underneath the notice, or the retried request re-sends
    /// it (with its thinking block).
    #[tokio::test]
    async fn empty_reply_drop_removes_the_clean_reply_behind_the_notice() {
        // Two summarizer calls: the cut splits the failed turn, so the
        // compaction summarizes the history and the turn prefix.
        let summary = || {
            pa_ai::faux::FauxResponseStep::Message(pa_ai::faux::faux_assistant_text_message(
                "the compaction summary",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ))
        };
        let registration = faux_registration(vec![summary(), summary()]);
        let model = registration.get_model();
        let (engine, agent) = session_with_probe(ScriptedProbe::running(
            Some(vec!["large_text".to_string()]),
            Some(vec!["small_value".to_string()]),
        ))
        .await;
        // The failed empty reply: a thinking-only assistant with a clean
        // `stop` reason, durable inside the compaction's kept tail.
        let empty_reply = || {
            SessionAgentMessage::Assistant(pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Thinking(
                    pa_types::ai::ThinkingContent {
                        thinking: "The answer is a short analogy.".to_string(),
                        thinking_signature: None,
                        redacted: None,
                        rest: serde_json::Map::default(),
                    },
                )],
                api: "openai-completions".to_string(),
                provider: "test".to_string(),
                model: "m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 0,
                rest: serde_json::Map::default(),
            })
        };
        {
            let persistence = engine.shared_persistence();
            let mut manager = persistence.lock().await;
            manager.append_message(empty_reply()).unwrap();
        }
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(
            matches!(outcome, CompactOutcome::Ran(run) if run.ipython_state.is_some()),
            "the kernel-backed compaction ran and landed its notice"
        );
        // The precondition the recovery drop must survive: the rebuilt
        // live context ends with the clean reply UNDER the notice (the
        // notice only precedes error rows).
        let messages = agent.state().await.messages;
        let last_two = &messages[messages.len() - 2..];
        assert!(
            matches!(
                &last_two[0],
                AgentMessage::Standard(pa_agent::types::Message::Assistant(assistant))
                    if assistant.stop_reason == pa_agent::types::StopReason::Stop
            ),
            "the clean reply sits under the notice: {messages:?}"
        );
        assert!(matches!(&last_two[1], AgentMessage::Custom(_)));
        // The recovery drop: the reply goes, the notice stays.
        engine
            .drop_trailing_assistant(
                crate::session_engine::TrailingAssistantFilter::AnyBehindCustom,
            )
            .await;
        let messages = agent.state().await.messages;
        assert!(
            matches!(messages.last(), Some(AgentMessage::Custom(_))),
            "the notice survives the drop: {messages:?}"
        );
        assert!(
            !messages.iter().any(|message| {
                matches!(
                    message,
                    AgentMessage::Standard(pa_agent::types::Message::Assistant(assistant))
                        if assistant.stop_reason == pa_agent::types::StopReason::Stop
                )
            }),
            "the empty reply is gone from the retried context: {messages:?}"
        );
        registration.unregister();
    }

    fn notices_in(messages: &[SessionAgentMessage]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| match message {
                SessionAgentMessage::Custom(custom)
                    if custom.custom_type == IPYTHON_STATE_CUSTOM_TYPE =>
                {
                    Some(custom.content.text())
                }
                _ => None,
            })
            .collect()
    }

    /// Discussion #3745: sessions already holding stacked notice copies are repaired on
    /// load, because the built context keeps only the newest copy; persisted rows stay.
    #[test]
    fn built_context_keeps_only_the_newest_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(tmp.path());
        session.append_message(user_turn("turn zero")).unwrap();
        for content in ["first copy", "second copy", "newest copy"] {
            session
                .append_custom_message(
                    IPYTHON_STATE_CUSTOM_TYPE,
                    UserContent::Text(content.to_string()),
                    false,
                    None,
                )
                .unwrap();
            session.append_message(user_turn("in between")).unwrap();
        }
        assert_eq!(
            notices_in(&session.active_context().messages),
            ["newest copy"]
        );
        assert_eq!(session.active_context().messages.len(), 5);
    }

    /// Discussion #3745: a compaction that keeps its cut point retains every earlier notice in
    /// its tail, and each run appends another, so the context grew by one notice per compaction
    /// until overflow recovery gave up. The built and live contexts hold only the newest.
    #[tokio::test]
    async fn repeated_compaction_keeps_one_notice_in_context() {
        let summaries = (0..4)
            .map(|_| {
                pa_ai::faux::FauxResponseStep::Message(pa_ai::faux::faux_assistant_text_message(
                    "the compaction summary",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            })
            .collect();
        let registration = faux_registration(summaries);
        let model = registration.get_model();
        let names: Vec<String> = (0..14_300).map(|index| format!("var_{index:05}")).collect();
        let (engine, agent) = session_with_probe(ScriptedProbe::running(None, Some(names))).await;
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(matches!(outcome, CompactOutcome::Ran(_)));
        // Keep everything from here on: the cut point stops moving, as in the report.
        engine.set_compaction_settings(crate::session_engine::compaction::CompactionSettings {
            keep_recent_tokens: 1_000_000,
            ..Default::default()
        });
        for round in 0..3 {
            engine
                .session_handle()
                .lock()
                .await
                .append_message(user_turn(&format!("follow-up {round}")))
                .unwrap();
            let outcome = compact_once(&engine, &model).await.unwrap();
            let CompactOutcome::Ran(run) = outcome else {
                panic!("expected compaction round {round} to run");
            };
            let row = run
                .ipython_state
                .expect("the notice lands every compaction");
            let built = engine
                .session_handle()
                .lock()
                .await
                .active_context()
                .messages;
            assert_eq!(notices_in(&built), [row.content.text()], "round {round}");
            let live = agent
                .state()
                .await
                .messages
                .iter()
                .filter(|message| {
                    matches!(message, AgentMessage::Custom(custom)
                    if custom.payload.get("customType").and_then(serde_json::Value::as_str)
                        == Some(IPYTHON_STATE_CUSTOM_TYPE))
                })
                .count();
            assert_eq!(live, 1, "round {round}");
        }
        registration.unregister();
    }

    /// Discussion #3745: once the cut moves past a notice, the summarizer request leaves it out;
    /// stacked copies in an old session would otherwise overflow that request.
    #[tokio::test]
    async fn the_summarizer_request_holds_no_notice() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
        let registration = faux_registration(vec![
            recording_step(seen.clone(), "the first compaction summary"),
            recording_step(seen.clone(), "the second compaction summary"),
        ]);
        let model = registration.get_model();
        let probe = ScriptedProbe::running(None, Some(vec!["v".to_string()]));
        let (engine, _agent) = session_with_probe(probe).await;
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(matches!(outcome, CompactOutcome::Ran(_)));
        for text in ["first follow-up", "second follow-up"] {
            engine
                .session_handle()
                .lock()
                .await
                .append_message(user_turn(text))
                .unwrap();
        }
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(matches!(outcome, CompactOutcome::Ran(_)));
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("first follow-up"));
        let entries = engine.entries().await;
        let prep =
            crate::session_engine::compact_session::prepare_compaction(&entries, 0).expect("prep");
        let serialized = crate::session_engine::compaction_exec::build_summarization_request(
            &entries[prep.boundary_start..prep.cut.first_kept_entry_index]
                .iter()
                .filter_map(|entry| match entry {
                    FileEntry::Message { message, .. } => Some(message.clone()),
                    FileEntry::CustomMessage { payload, .. }
                        if payload.custom_type != IPYTHON_STATE_CUSTOM_TYPE =>
                    {
                        Some(SessionAgentMessage::Custom(
                            pa_types::session::CustomMessage {
                                custom_type: payload.custom_type.clone(),
                                content: payload.content.clone(),
                                display: payload.display,
                                details: payload.details.clone(),
                                timestamp: 0,
                                rest: serde_json::Map::default(),
                            },
                        ))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
            None,
            prep.previous_summary.as_deref(),
            None,
            16_384,
        );
        let serialized_text = match &serialized[0] {
            SessionAgentMessage::User(u) => u.content.text(),
            _ => panic!("expected user message"),
        };
        assert!(!serialized_text.contains("[python-state]"));
        registration.unregister();
    }

    #[tokio::test]
    async fn back_to_back_compact_without_a_kernel_still_skips() {
        let registration = faux_registration(vec![pa_ai::faux::FauxResponseStep::Message(
            pa_ai::faux::faux_assistant_text_message(
                "the compaction summary",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ),
        )]);
        let model = registration.get_model();
        let (engine, _agent) = session_with_probe(ScriptedProbe::idle()).await;
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert!(matches!(outcome, CompactOutcome::Ran(_)));
        assert!(engine.entries().await.iter().all(|entry| {
            !matches!(entry, FileEntry::CustomMessage { payload, .. } if payload.custom_type == IPYTHON_STATE_CUSTOM_TYPE)
        }));
        let outcome = compact_once(&engine, &model).await.unwrap();
        assert_eq!(
            outcome,
            CompactOutcome::Skipped(CompactSkip::AlreadyCompacted)
        );
        registration.unregister();
    }
}
