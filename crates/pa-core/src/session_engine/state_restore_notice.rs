//! The resumed-session kernel-state notice (`ipython_state_restored`): a resumed session
//! spawns a fresh kernel and the namespace snapshot revives the variables; the
//! provisioner's `on_restore` seam reports the outcome so the model is told BEFORE
//! the first turn. The fresh kernel owns nothing, so this notice never prunes.

use pa_types::session::CustomMessage;

use crate::kernel::state_snapshot::RestoreResult;

pub const IPYTHON_STATE_RESTORED_CUSTOM_TYPE: &str = "ipython_state_restored";

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn pluralized_count(count: usize, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };
    format!("{count} {noun}")
}

/// The notice text: the `[python-state-restored]` header, the lead summary with
/// counts and the cwd/env reset disclosure, and a second section listing
/// revived/failed names plus a recovery hint when anything could not be restored.
#[must_use]
pub fn notice_content(result: &RestoreResult) -> String {
    let summary = format!(
        "Kernel restarted \u{b7} {} \u{b7} {} \u{b7} cwd and environment reset",
        pluralized_count(result.restored.len(), "restored value", "restored values"),
        pluralized_count(result.failed.len(), "restore failure", "restore failures"),
    );

    let mut lines = vec![
        "[python-state-restored]".to_string(),
        String::new(),
        summary,
        "The working directory and environment variables were reset to the session defaults; re-apply any os.chdir(...) or os.environ[...] changes you still need.".to_string(),
        String::new(),
    ];

    if result.restored.is_empty() {
        lines.push(
            "Your previous Python kernel state could not be revived; the kernel is starting fresh."
                .to_string(),
        );
        if let Some(error) = &result.load_error {
            lines.push(format!("Reason: {error}."));
        }
    } else {
        lines.push(format!(
            "Your Python kernel state was revived from your previous session. These names are available again: {}.",
            result.restored.join(", ")
        ));
    }

    if !result.failed.is_empty() {
        lines.push(format!(
            "These could not be restored: {}.",
            result
                .failed
                .iter()
                .map(|skip| skip.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if result.restored.is_empty() || !result.failed.is_empty() {
        lines.push(
            "Re-create only the in-memory values, imports, or loaded data you still need, and check existing state or files before repeating any external action."
                .to_string(),
        );
    }

    lines.join("\n")
}

/// The next-turn notice row: display true, structured restore facts in `details`
/// (preserving `details.restored` for existing consumers); the row rides the next
/// admitted turn ahead of its prompt.
#[must_use]
pub fn notice_message(result: &RestoreResult) -> CustomMessage {
    let failed_names: Vec<&str> = result
        .failed
        .iter()
        .map(|skip| skip.name.as_str())
        .collect();
    CustomMessage {
        custom_type: IPYTHON_STATE_RESTORED_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(notice_content(result)),
        display: true,
        details: Some(serde_json::json!({
            "restored": !result.restored.is_empty(),
            "kernelRestarted": true,
            "restoredCount": result.restored.len(),
            "failedCount": result.failed.len(),
            "restoredNames": result.restored,
            "failedNames": failed_names,
            "loadError": result.load_error,
            "cwdReset": true,
            "envReset": true,
        })),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::state_snapshot::SnapshotSkip;

    fn restore(restored: Vec<&str>, failed: Vec<(&str, &str)>) -> RestoreResult {
        RestoreResult {
            restored: restored.into_iter().map(str::to_string).collect(),
            failed: failed
                .into_iter()
                .map(|(name, reason)| SnapshotSkip {
                    name: name.to_string(),
                    reason: reason.to_string(),
                })
                .collect(),
            load_error: None,
            path: std::path::PathBuf::from("/tmp/art/kernel-state.dill"),
        }
    }

    #[test]
    fn revived_notice_lists_names_after_lead_summary() {
        let message = notice_message(&restore(vec!["data", "helper"], vec![]));
        assert_eq!(message.custom_type, "ipython_state_restored");
        assert!(message.display);
        assert_eq!(
            message.details,
            Some(serde_json::json!({
                "restored": true,
                "kernelRestarted": true,
                "restoredCount": 2,
                "failedCount": 0,
                "restoredNames": ["data", "helper"],
                "failedNames": [],
                "loadError": null,
                "cwdReset": true,
                "envReset": true,
            }))
        );
        let pa_types::ai::UserContent::Text(content) = &message.content else {
            panic!("text content");
        };
        assert_eq!(
            content,
            "[python-state-restored]\n\nKernel restarted \u{b7} 2 restored values \u{b7} 0 restore failures \u{b7} cwd and environment reset\nThe working directory and environment variables were reset to the session defaults; re-apply any os.chdir(...) or os.environ[...] changes you still need.\n\nYour Python kernel state was revived from your previous session. These names are available again: data, helper."
        );
    }

    #[test]
    fn empty_restore_notifies_fresh_kernel() {
        let message = notice_message(&restore(vec![], vec![]));
        assert_eq!(
            message.details,
            Some(serde_json::json!({
                "restored": false,
                "kernelRestarted": true,
                "restoredCount": 0,
                "failedCount": 0,
                "restoredNames": [],
                "failedNames": [],
                "loadError": null,
                "cwdReset": true,
                "envReset": true,
            }))
        );
        let pa_types::ai::UserContent::Text(content) = &message.content else {
            panic!("text content");
        };
        assert_eq!(
            content,
            "[python-state-restored]\n\nKernel restarted \u{b7} 0 restored values \u{b7} 0 restore failures \u{b7} cwd and environment reset\nThe working directory and environment variables were reset to the session defaults; re-apply any os.chdir(...) or os.environ[...] changes you still need.\n\nYour previous Python kernel state could not be revived; the kernel is starting fresh.\nRe-create only the in-memory values, imports, or loaded data you still need, and check existing state or files before repeating any external action."
        );
    }

    #[test]
    fn notice_leads_with_counts_and_cwd_env_reset_before_names_and_sets_structured_details() {
        let message = notice_message(&restore(
            vec!["alpha", "beta"],
            vec![("sock", "cannot pickle")],
        ));
        let pa_types::ai::UserContent::Text(content) = &message.content else {
            panic!("text content");
        };
        let summary = "Kernel restarted \u{b7} 2 restored values \u{b7} 1 restore failure \u{b7} cwd and environment reset";
        let reset = "The working directory and environment variables were reset to the session defaults; re-apply any os.chdir(...) or os.environ[...] changes you still need.";
        let summary_idx = content.find(summary).expect("lead summary line");
        let reset_idx = content.find(reset).expect("cwd/env reset line");
        let names_idx = content.find("alpha, beta").expect("revived names list");
        let failed_idx = content.find("sock").expect("failed name");
        assert!(
            summary_idx < reset_idx && reset_idx < names_idx && names_idx < failed_idx,
            "summary and cwd/env reset must precede variable details:\n{content}"
        );
        assert!(
            content.contains("These could not be restored: sock."),
            "failed names must be listed:\n{content}"
        );
        assert!(
            content.contains("check existing state or files before repeating any external action"),
            "recovery hint must warn against repeating external actions:\n{content}"
        );
        assert_eq!(
            message.details,
            Some(serde_json::json!({
                "restored": true,
                "kernelRestarted": true,
                "restoredCount": 2,
                "failedCount": 1,
                "restoredNames": ["alpha", "beta"],
                "failedNames": ["sock"],
                "loadError": null,
                "cwdReset": true,
                "envReset": true,
            }))
        );
    }

    #[test]
    fn singular_counts_and_empty_restore_with_failures_do_not_duplicate_hint() {
        let single = notice_content(&restore(vec!["data"], vec![("sock", "cannot pickle")]));
        assert!(
            single.contains("Kernel restarted \u{b7} 1 restored value \u{b7} 1 restore failure \u{b7} cwd and environment reset"),
            "{single}"
        );

        let all_failed = notice_content(&restore(
            vec![],
            vec![("sock", "cannot pickle"), ("conn", "cannot pickle")],
        ));
        assert!(
            all_failed.contains("Kernel restarted \u{b7} 0 restored values \u{b7} 2 restore failures \u{b7} cwd and environment reset"),
            "{all_failed}"
        );
        assert!(all_failed.contains("These could not be restored: sock, conn."));
        assert_eq!(
            all_failed
                .matches("check existing state or files before repeating any external action")
                .count(),
            1,
            "recovery hint must appear once:\n{all_failed}"
        );
    }

    #[test]
    fn plain_compaction_notice_does_not_look_like_kernel_restart() {
        let compaction =
            super::super::ipython_state::notice_content(None, Some(&["data".to_string()]));
        assert!(compaction.contains("[python-state]"), "{compaction}");
        assert!(
            compaction.contains("persisted through compaction"),
            "{compaction}"
        );
        assert!(
            !compaction.contains("Kernel restarted")
                && !compaction.contains("cwd and environment reset")
                && !compaction.contains("[python-state-restored]"),
            "plain compaction must not look like a kernel restart:\n{compaction}"
        );
    }
}
