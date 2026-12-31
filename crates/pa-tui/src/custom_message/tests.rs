use super::*;
use crate::{Line, Span};
use serde_json::json;

fn decoded(message: &serde_json::Value) -> Vec<ChatEntry> {
    custom_message_entries(message)
}

#[test]
fn non_display_rows_render_nothing() {
    // TS skips display=false rows everywhere (harness digests,
    // refinement notices, worker recovery are bookkeeping).
    for custom_type in [
        "harness_digest",
        "refinement_notice",
        "prime-agent.worker_recovery",
        AGENT_MESSAGE_CUSTOM_TYPE,
    ] {
        let entries = decoded(&json!({
            "role": "custom",
            "customType": custom_type,
            "content": "kept out of the transcript",
            "display": false,
            "details": { "id": "agentmsg_1", "message": "body" },
        }));
        assert!(entries.is_empty(), "{custom_type} rendered {entries:?}");
    }
}

#[test]
fn bookkeeping_types_render_the_generic_box_when_displayed() {
    // A stray display=true bookkeeping row falls through to the
    // generic box (in practice these persist with display=false).
    for custom_type in [
        "harness_digest",
        "refinement_notice",
        "prime-agent.worker_recovery",
        "ipython_state",
        "thread_goal_state",
    ] {
        let entries = decoded(&json!({
            "role": "custom",
            "customType": custom_type,
            "content": "digest",
            "display": true,
        }));
        assert!(
            matches!(
                entries.as_slice(),
                [ChatEntry::CustomPanel(row)]
                    if row.custom_type == custom_type
                        && row.content == "digest"
            ),
            "{custom_type} rendered {entries:?}"
        );
    }
}

#[test]
fn injected_prompt_kinds_decode() {
    let heartbeat = decoded(&json!({
        "role": "custom",
        "customType": HEARTBEAT_PROMPT_CUSTOM_TYPE,
        "content": "[heartbeat: every 10m run#0]\n\nnudge",
        "display": true,
        "details": { "jobId": "j1", "schedule": "every 10m", "runCount": 0 },
    }));
    assert!(matches!(
        heartbeat.as_slice(),
        [ChatEntry::InjectedPrompt(boxed)]
            if matches!(boxed.kind, InjectedPromptKind::Heartbeat { ref schedule }
                if schedule.as_deref() == Some("every 10m"))
    ));
    let goal = decoded(&json!({
        "role": "custom",
        "customType": GOAL_CONTEXT_CUSTOM_TYPE,
        "content": "[goal: continuation]",
        "display": true,
        "details": { "kind": "continuation", "objective": "ship it" },
    }));
    assert!(matches!(
        goal.as_slice(),
        [ChatEntry::InjectedPrompt(boxed)]
            if matches!(&boxed.kind,
                InjectedPromptKind::Goal { kind, objective }
                    if kind.as_deref() == Some("continuation")
                        && objective.as_deref() == Some("ship it"))
    ));
    let restored = decoded(&json!({
        "role": "custom",
        "customType": IPYTHON_STATE_RESTORED_CUSTOM_TYPE,
        "content": "[python-state-restored]",
        "display": true,
        "details": { "restored": false },
    }));
    assert!(matches!(
        restored.as_slice(),
        [ChatEntry::InjectedPrompt(boxed)]
            if matches!(boxed.kind, InjectedPromptKind::KernelRestored { restored: false })
    ));
    // The kernel-state row carries no expandable body.
    let restored = decoded(&json!({
        "role": "custom",
        "customType": IPYTHON_STATE_RESTORED_CUSTOM_TYPE,
        "content": "[python-state-restored]",
        "display": true,
        "details": { "restored": true },
    }));
    assert!(matches!(
        restored.as_slice(),
        [ChatEntry::InjectedPrompt(boxed)] if boxed.body.is_none()
    ));
}

/// The RLM child status notices decode to the subagent-mail class
/// (the operator's 2026-10-01 directive: "the factory child status
/// notices should be like subagent messages not user messages"): the
/// row carries the child as its counterpart and the notice text as
/// the body, and it never renders as a turn-prompt (injected) or
/// user row — the class assertion is the mutation pin (routing the
/// types back through the injected-prompt arm fails it).
#[test]
fn rlm_child_notice_rows_decode_to_the_agent_message_class() {
    let notices = [
        (
            RLM_CHILD_FAILURE_CUSTOM_TYPE,
            "[child-failed child:lane]\n\nboom",
            json!({ "childId": "sub-1", "sessionName": "lane", "error": "boom" }),
        ),
        (
            RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
            "[child-exited: no-reply child:lane]\n\nLast assistant text: done",
            json!({ "childId": "sub-2", "sessionName": "lane", "kind": "completed_without_reply" }),
        ),
        (
            RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
            "[child-exited: cancelled child:cancel-worker]\n\nDeleted by parent",
            json!({ "childId": "sub-3", "sessionName": "cancel-worker", "kind": "cancelled", "reason": "Deleted by parent" }),
        ),
    ];
    for (custom_type, content, details) in notices {
        let entries = decoded(&json!({
            "role": "custom",
            "customType": custom_type,
            "content": content,
            "display": true,
            "details": details,
        }));
        let row = match entries.as_slice() {
            [ChatEntry::AgentMessage(row)] => row,
            other => panic!("{custom_type} must decode to the agent-message class: {other:?}"),
        };
        assert_eq!(row.counterpart, details["sessionName"]);
        // The content rides intact as the body (outcome wording and
        // the child's last text included).
        assert_eq!(row.message, content);
        assert!(
            !matches!(
                entries.as_slice(),
                [ChatEntry::InjectedPrompt(_) | ChatEntry::User { .. }]
            ),
            "{custom_type} must not render as a turn-prompt/user row"
        );
    }
    // The pre-details wire rows keep their identity: the name comes
    // from the `child:<name>]` content token.
    let entries = decoded(&json!({
        "role": "custom",
        "customType": RLM_CHILD_FAILURE_CUSTOM_TYPE,
        "content": "[child-failed child:legacy-worker]\n\nspawn failed",
        "display": true,
        "details": serde_json::Value::Null,
    }));
    assert!(matches!(
        entries.as_slice(),
        [ChatEntry::AgentMessage(row)]
            if row.counterpart == "legacy-worker"
                && row.message == "[child-failed child:legacy-worker]\n\nspawn failed"
    ));
}

/// The unavailable-skills row decodes the failed names and keeps the
/// full report as its expandable body.
#[test]
fn python_skills_unavailable_row_decodes() {
    let unavailable = decoded(&json!({
        "role": "custom",
        "customType": PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE,
        "content": "[python-skills-unavailable]\n\n- websearch: No module named 'websearch'",
        "display": true,
        "details": { "skills": ["websearch", "edit"] },
    }));
    assert!(matches!(
        unavailable.as_slice(),
        [ChatEntry::InjectedPrompt(boxed)]
            if matches!(&boxed.kind,
                InjectedPromptKind::PythonSkillsUnavailable { skills }
                    if skills == &vec!["websearch".to_string(), "edit".to_string()])
                && boxed.body.as_deref() == Some("[python-skills-unavailable]\n\n- websearch: No module named 'websearch'")
    ));
}

#[test]
fn shell_completion_decodes_details() {
    let completion = |details: serde_json::Value| {
        decoded(&json!({
            "role": "custom",
            "customType": ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
            "content": "[bash-done pid:4371 exit:0]\n\nCommand: \"ls\"",
            "display": true,
            "details": details,
        }))
    };
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "ls", "exitCode": 0 })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command finished"
                && row.outcome == ShellCompletionOutcome::Finished
    ));
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "ls", "exitCode": 2 })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command failed \u{b7} exit 2"
                && row.outcome == ShellCompletionOutcome::Failed
    ));
    // Explicit .kill() provenance distinguishes a stopped shell from a
    // natural nonzero exit (including Windows raw exit code 1 and POSIX
    // signal codes) while keeping the raw exit code visible.
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": 1, "stopped": true })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command stopped \u{b7} exit 1"
                && row.outcome == ShellCompletionOutcome::Stopped
    ));
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": -15, "stopped": true })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command stopped \u{b7} exit -15"
                && row.outcome == ShellCompletionOutcome::Stopped
    ));
    // External kill or natural exit 1 without explicit stop provenance still renders as failure.
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": 1 })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command failed \u{b7} exit 1"
                && row.outcome == ShellCompletionOutcome::Failed
    ));
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": -15, "stopped": false })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command failed \u{b7} exit -15"
                && row.outcome == ShellCompletionOutcome::Failed
    ));
    // Exit 0 remains unchanged even if stopped is present in details.
    assert!(matches!(
        completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": 0, "stopped": true })).as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command finished"
                && row.outcome == ShellCompletionOutcome::Finished
    ));
    // An invalid details block keeps the default finished row and the JSON
    // content fallback.
    let entries = decoded(&json!({
        "role": "custom",
        "customType": ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
        "content": [{ "type": "text", "text": "[bash-done]" }],
        "display": true,
        "details": { "pid": -1, "exitCode": 3 },
    }));
    assert!(matches!(
        entries.as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background shell command finished"
                && row.outcome == ShellCompletionOutcome::Finished
                && row.content.starts_with("[{")
    ));
}

#[test]
fn cell_completion_decodes_into_the_shell_completion_row() {
    // The full-row lane's rich completion: the summary carries the
    // outcome and duration, the body the notice text and one metadata
    // row per image.
    let entries = decoded(&json!({
        "role": "custom",
        "customType": ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
        "content": [
            { "type": "text", "text": "[cell-done id:c1 status:ok duration:339.9s]\n\nplotted" },
            { "type": "image", "data": "iVBORwAAAAAAAAAAAAAAAAAAAEAAAAAg", "mimeType": "image/png" },
        ],
        "display": true,
        "details": { "cellId": "c1", "status": "ok", "durationMs": 339_900, "reason": "wait-budget:60000" },
    }));
    let [ChatEntry::ShellCompletion(row)] = entries.as_slice() else {
        panic!("{entries:?}");
    };
    assert_eq!(row.label, "Background cell finished \u{b7} 339.9s");
    assert_eq!(row.outcome, ShellCompletionOutcome::Finished);
    assert_eq!(
        row.content,
        "[cell-done id:c1 status:ok duration:339.9s]\n\nplotted\n[image/png \u{b7} 64\u{d7}32]"
    );
    let entries = decoded(&json!({
        "role": "custom",
        "customType": ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
        "content": "[cell-done id:c2 status:error duration:1.2s]\n\nValueError: boom",
        "display": true,
        "details": { "cellId": "c2", "status": "error", "durationMs": 1_200, "reason": "interrupted" },
    }));
    assert!(matches!(
        entries.as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Background cell failed \u{b7} 1.2s"
                && row.outcome == ShellCompletionOutcome::Failed
                && row.content.ends_with("ValueError: boom")
    ));
}

#[test]
fn factory_progress_decodes_into_the_shell_completion_row() {
    let progress = |kind: &str| {
        decoded(&json!({
            "role": "custom",
            "customType": FACTORY_PROGRESS_NOTICE_CUSTOM_TYPE,
            "content": format!("[factory-progress run:run-1] {kind}: all nodes settled"),
            "display": true,
            "details": { "runId": "run-1", "kind": kind, "detail": "all nodes settled" },
        }))
    };
    assert!(matches!(
        progress("finished").as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Factory run finished \u{b7} run-1"
                && row.outcome == ShellCompletionOutcome::Finished
    ));
    assert!(matches!(
        progress("budget_exceeded").as_slice(),
        [ChatEntry::ShellCompletion(row)]
            if row.label == "Factory run budget exceeded \u{b7} run-1"
                && row.outcome == ShellCompletionOutcome::Failed
                && row.content == "[factory-progress run:run-1] budget_exceeded: all nodes settled"
    ));
}

#[test]
fn agent_messages_and_inbox_notices_decode_for_expanded_mode() {
    use crate::chat::Detail;

    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let received = decoded(&json!({
        "role": "custom",
        "customType": AGENT_MESSAGE_CUSTOM_TYPE,
        "content": "[from probe] full prompt",
        "display": true,
        "details": { "id": "agentmsg_1", "message": "ready", "from": { "sessionName": "probe" } },
    }));
    let [ChatEntry::AgentMessage(agent_row)] = received.as_slice() else {
        panic!("expected agent message row: {received:?}");
    };
    assert_eq!(agent_row.counterpart, "probe");
    assert_eq!(agent_row.message, "ready");
    assert!(agent_row.expanded_only);
    assert!(render::render_agent_message(agent_row, Detail::Overview, &theme, 60, true).is_empty());
    assert_eq!(
        geometry::agent_message_row_count(agent_row, Detail::Overview, &theme, 60, true),
        0
    );
    let expanded_agent = render::render_agent_message(agent_row, Detail::All, &theme, 60, true);
    assert_eq!(
        expanded_agent.len(),
        geometry::agent_message_row_count(agent_row, Detail::All, &theme, 60, true)
    );
    let expanded_agent_text = plain_rows(&expanded_agent).join("\n");
    assert!(expanded_agent_text.contains("Agent message"));
    assert!(expanded_agent_text.contains("probe"));
    assert!(expanded_agent_text.contains("ready"));

    let fallback = decoded(&json!({
        "role": "custom",
        "customType": AGENT_MESSAGE_CUSTOM_TYPE,
        "content": "[from fallback-bot] raw prompt",
        "display": true,
        "details": { "id": 1, "message": null },
    }));
    let [ChatEntry::AgentMessage(fallback_row)] = fallback.as_slice() else {
        panic!("expected fallback agent row: {fallback:?}");
    };
    assert_eq!(fallback_row.counterpart, "fallback-bot");
    assert_eq!(fallback_row.message, "[from fallback-bot] raw prompt");
    assert!(fallback_row.expanded_only);

    let relation_only = decoded(&json!({
        "role": "custom",
        "customType": AGENT_MESSAGE_CUSTOM_TYPE,
        "content": "plain body without header",
        "display": true,
        "details": { "id": "agentmsg_2", "message": "hello", "fromRelationship": "parent" },
    }));
    let [ChatEntry::AgentMessage(relation_row)] = relation_only.as_slice() else {
        panic!("expected agent row: {relation_only:?}");
    };
    assert_eq!(relation_row.counterpart, "unknown");

    for (details, expected_sender, expected_class) in [
        (
            json!({ "sender": "Agent inbox", "class": "arrival", "count": 1 }),
            "Agent inbox",
            "arrival",
        ),
        (json!({ "class": "reminder" }), "Agent inbox", "reminder"),
        (
            json!({ "sender": "Agent inbox", "class": 2 }),
            "Agent inbox",
            "notice",
        ),
    ] {
        let entries = decoded(&json!({
            "role": "custom",
            "customType": INBOX_NOTICE_CUSTOM_TYPE,
            "content": "[inbox 19:14 UTC] 1 new message (bash-done)",
            "display": true,
            "details": details,
        }));
        let [ChatEntry::InboxNotice(notice)] = entries.as_slice() else {
            panic!("expected inbox notice row: {entries:?}");
        };
        assert_eq!(notice.sender, expected_sender);
        assert_eq!(notice.class, expected_class);
        assert_eq!(notice.text, "[inbox 19:14 UTC] 1 new message (bash-done)");
        assert!(render::render_inbox_notice(notice, Detail::Overview, &theme, 60, true).is_empty());
        assert_eq!(
            geometry::inbox_notice_row_count(notice, Detail::Overview, &theme, 60, true),
            0
        );
        let expanded = render::render_inbox_notice(notice, Detail::All, &theme, 60, true);
        assert_eq!(
            expanded.len(),
            geometry::inbox_notice_row_count(notice, Detail::All, &theme, 60, true)
        );
        let expanded_text = plain_rows(&expanded).join("\n");
        assert!(expanded_text.contains(expected_sender));
        assert!(expanded_text.contains(expected_class));
        assert!(expanded_text.contains("[inbox 19:14 UTC] 1 new message (bash-done)"));
    }
}

#[test]
fn compaction_outcome_maps_to_status_rows() {
    let skipped = decoded(&json!({
        "role": "custom",
        "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
        "content": "Compaction skipped: below threshold",
        "display": true,
        "details": { "reason": "threshold", "outcome": "skipped" },
    }));
    assert_eq!(
        skipped,
        vec![ChatEntry::Status {
            text: "Compaction skipped: below threshold".to_string(),
            kind: StatusKind::Warning,
        }]
    );
    let failed = decoded(&json!({
        "role": "custom",
        "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
        "content": "Compaction failed",
        "display": true,
        "details": { "reason": "requested", "outcome": "failed" },
    }));
    assert_eq!(
        failed,
        vec![ChatEntry::Status {
            text: "Compaction failed".to_string(),
            kind: StatusKind::Error,
        }]
    );
    // The empty-reply recovery arm's outcome rows render like any
    // other unsuccessful compaction instead of the malformed notice.
    let empty_reply = decoded(&json!({
        "role": "custom",
        "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
        "content": "Auto-compaction skipped: Session is too short to compact",
        "display": true,
        "details": { "reason": "empty_reply", "outcome": "skipped" },
    }));
    assert_eq!(
        empty_reply,
        vec![ChatEntry::Status {
            text: "Auto-compaction skipped: Session is too short to compact".to_string(),
            kind: StatusKind::Warning,
        }]
    );
    let malformed = decoded(&json!({
        "role": "custom",
        "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
        "content": "Compaction?",
        "display": true,
        "details": { "reason": "wat" },
    }));
    assert_eq!(
        malformed,
        vec![ChatEntry::Status {
            text: "[Malformed compaction outcome message]".to_string(),
            kind: StatusKind::Error,
        }]
    );
}

#[test]
fn unknown_displayed_types_render_the_generic_box() {
    let entries = decoded(&json!({
        "role": "custom",
        "customType": "autonomous_status",
        "content": "[autonomous-status: on]",
        "display": true,
        "details": { "enabled": true },
    }));
    assert!(matches!(
        entries.as_slice(),
        [ChatEntry::CustomPanel(row)]
            if row.custom_type == "autonomous_status"
                && row.content == "[autonomous-status: on]"
    ));
}

/// Flattened rows with the trailing padding trimmed (whole-vector
/// equality against the painted transcript text).
fn plain_rows(rows: &[Line]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|span| span.content.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// One gutter for every expandable chat body: the dim gutter row sits right
/// below the header, the rest on the four-column indent, and the collapsed rows stay bare.
#[test]
fn expandable_bodies_hang_on_one_gutter() {
    use crate::chat::Detail;
    use crate::compaction_row::render_compaction_summary;
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let gutter = Span::styled(
        crate::branch::BRANCH_GUTTER.to_string(),
        theme.fg_style(ThemeColor::Dim),
    );
    // 57 columns wrap at the branch content width 56: one full row
    // plus one.
    let body = "w".repeat(57);
    let head = format!(" {}{}", crate::branch::BRANCH_GUTTER, "w".repeat(56));
    let tail = format!("{}w", crate::branch::BRANCH_INDENT);
    let skill = SkillInvocationRow {
        name: "review".to_string(),
        content: body.clone(),
    };
    let goal = InjectedPromptRow {
        kind: InjectedPromptKind::Goal {
            kind: Some("continuation".to_string()),
            objective: Some("Ship.".to_string()),
        },
        body: Some(body.clone()),
    };
    let shell = ShellCompletionRow {
        label: "Background shell command finished".to_string(),
        outcome: ShellCompletionOutcome::Finished,
        content: body.clone(),
    };
    let panel = CustomPanelRow {
        custom_type: "notice".to_string(),
        content: body.clone(),
    };
    let compacted = format!(" {body}");
    // (collapsed rows + their expected text, expanded rows, expanded
    // header text)
    let cases = vec![
        (
            Some((
                skill_invocation::render_skill_invocation(
                    &skill,
                    Detail::Overview,
                    &theme,
                    60,
                    false,
                ),
                vec![" [skill] review"],
            )),
            skill_invocation::render_skill_invocation(&skill, Detail::All, &theme, 60, false),
            vec![" [skill] review"],
        ),
        (
            Some((
                injected_prompt::render_injected_prompt(&goal, Detail::Overview, &theme, 60, true),
                vec!["", " Goal continuation \u{b7} Ship."],
            )),
            injected_prompt::render_injected_prompt(&goal, Detail::All, &theme, 60, true),
            vec!["", " Goal continuation \u{b7} Ship."],
        ),
        (
            Some((
                render::render_shell_completion(&shell, Detail::Overview, &theme, 60, false),
                vec![" \u{2713} Background shell command finished"],
            )),
            render::render_shell_completion(&shell, Detail::All, &theme, 60, false),
            vec![" \u{2713} Background shell command finished"],
        ),
        (
            None,
            render::render_custom_panel(&panel, &theme, 60),
            vec!["", " [notice]"],
        ),
        (
            Some((
                render_compaction_summary(&body, 480, None, false, &theme, 60),
                vec![" \u{25c6} Context compacted", compacted.as_str()],
            )),
            render_compaction_summary(&body, 480, None, true, &theme, 60),
            vec![" \u{25c6} Context compacted \u{b7} Compacted from 480 tokens"],
        ),
    ];
    for (collapsed, expanded, header) in cases {
        if let Some((rows, text)) = collapsed {
            assert_eq!(plain_rows(&rows), text, "{rows:?}");
        }
        let mut text = header.clone();
        text.extend([head.as_str(), tail.as_str()]);
        assert_eq!(plain_rows(&expanded), text, "{expanded:?}");
        assert_eq!(expanded[header.len()][1], gutter, "{expanded:?}");
    }
}
