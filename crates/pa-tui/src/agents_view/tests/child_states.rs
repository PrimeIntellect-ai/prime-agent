//! Spawned child state rendering (T-0207 / Discussion #4268): running,
//! settled with answer, settled empty, failed/cancelled (with or without
//! detail), and explicit reply delivery render as distinct states.

use super::*;
use serde_json::json;

fn child_snapshot(
    id: &str,
    name: &str,
    roster_status: &str,
    extra: &serde_json::Value,
) -> serde_json::Value {
    let mut summary = child_summary(id, "p", name);
    if let (Some(dst), Some(src)) = (summary.as_object_mut(), extra.as_object()) {
        for (key, value) in src {
            dst.insert(key.clone(), value.clone());
        }
    }
    roster_entry(id, roster_status, &summary)
}

fn expanded_mode(children: Vec<serde_json::Value>) -> AgentsViewMode {
    let mut mode = mode_with_parent_and_child();
    let mut roster = vec![roster_entry("p", "idle", &parent_summary("p"))];
    roster.extend(children);
    mode.roster = roster;
    mode.expanded_parents.insert("file:/x/p.jsonl".to_string());
    mode.rebuild_rows();
    mode
}

fn find_row_index(mode: &AgentsViewMode, title: &str) -> usize {
    mode.rows
        .iter()
        .position(|row| row.title == title)
        .unwrap_or_else(|| panic!("row {title:?} missing from {:?}", mode.rows))
}

fn rendered_row_text(mode: &AgentsViewMode, title: &str, width: usize) -> String {
    let index = find_row_index(mode, title);
    let layout = build_layout(&mode.rows, width);
    flat(&mode.render_row(&mode.rows[index], &layout, width, false))
}

fn rendered_detail_text(mode: &AgentsViewMode, title: &str, width: usize) -> String {
    let index = find_row_index(mode, title);
    mode.render_note_details(&mode.rows[index], width)
        .iter()
        .map(flat)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Discussion #4268 acceptance: feed synthetic snapshots for running, settled
/// with answer (no explicit reply), settled with answer + explicit reply,
/// settled without an answer, and error with no detail, and verify every one
/// renders distinctly on both the row and the selected detail block.
#[test]
fn spawned_children_render_distinct_row_and_detail_states() {
    let mode = expanded_mode(vec![
        child_snapshot(
            "c-run",
            "kid-run",
            "running",
            &json!({
                "taskState": "running",
                "repliedSinceTask": false,
            }),
        ),
        child_snapshot(
            "c-ans",
            "kid-ans",
            "idle",
            &json!({
                "taskState": "completed",
                "answerPreview": "verified 3 files",
                "repliedSinceTask": false,
            }),
        ),
        child_snapshot(
            "c-rep",
            "kid-rep",
            "idle",
            &json!({
                "taskState": "completed",
                "answerPreview": "verified 3 files",
                "repliedSinceTask": true,
            }),
        ),
        child_snapshot(
            "c-empty",
            "kid-empty",
            "idle",
            &json!({
                "taskState": "completed",
                "repliedSinceTask": false,
            }),
        ),
        child_snapshot(
            "c-err-bare",
            "kid-err",
            "idle",
            &json!({
                "taskState": "error",
                "repliedSinceTask": false,
            }),
        ),
        child_snapshot(
            "c-err-detail",
            "kid-err2",
            "idle",
            &json!({
                "taskState": "error",
                "error": "provider 429 rate limit",
                "repliedSinceTask": false,
            }),
        ),
        child_snapshot(
            "c-cancel",
            "kid-can",
            "idle",
            &json!({
                "taskState": "cancelled",
                "error": "stopped by parent",
                "repliedSinceTask": false,
            }),
        ),
    ]);

    let run_row = rendered_row_text(&mode, "kid-run", 120);
    let ans_row = rendered_row_text(&mode, "kid-ans", 120);
    let rep_row = rendered_row_text(&mode, "kid-rep", 120);
    let empty_row = rendered_row_text(&mode, "kid-empty", 120);
    let err_bare_row = rendered_row_text(&mode, "kid-err", 120);
    let err_detail_row = rendered_row_text(&mode, "kid-err2", 120);
    let cancel_row = rendered_row_text(&mode, "kid-can", 120);

    assert!(run_row.contains("running"), "running row: {run_row:?}");
    assert!(
        ans_row.contains("answered") && !ans_row.contains("replied"),
        "settled answer without explicit reply: {ans_row:?}"
    );
    assert!(
        rep_row.contains("answered") && rep_row.contains("replied"),
        "settled answer with explicit reply: {rep_row:?}"
    );
    assert!(
        empty_row.contains("no answer") && !empty_row.contains("error"),
        "settled empty row: {empty_row:?}"
    );
    assert!(
        err_bare_row.contains("error") && !err_bare_row.contains("no answer"),
        "bare error must stay visibly error, never empty answer: {err_bare_row:?}"
    );
    assert!(
        err_detail_row.contains("error"),
        "error with detail row: {err_detail_row:?}"
    );
    assert!(
        cancel_row.contains("cancelled") && !cancel_row.contains("error"),
        "cancelled row: {cancel_row:?}"
    );

    // Distinct row icons and tones.
    let layout = build_layout(&mode.rows, 120);
    let icon_span = |title: &str| {
        let index = find_row_index(&mode, title);
        let line = mode.render_row(&mode.rows[index], &layout, 120, false);
        line.into_iter()
            .find(|span| !span.content.trim().is_empty())
            .expect("row has an icon span")
    };
    assert_eq!(icon_span("kid-ans").content, "\u{2713}");
    assert_eq!(
        icon_span("kid-ans").style,
        mode.theme
            .fg_style(ThemeColor::Success)
            .add_modifier(ratatui::style::Modifier::BOLD)
    );
    assert_eq!(icon_span("kid-empty").content, "\u{25cb}");
    assert_eq!(icon_span("kid-err").content, "\u{2715}");
    assert_eq!(
        icon_span("kid-err").style,
        mode.theme
            .fg_style(ThemeColor::Error)
            .add_modifier(ratatui::style::Modifier::BOLD)
    );
    assert_eq!(icon_span("kid-can").content, "\u{2298}");

    // Selected-row detail blocks carry full state, reply channel, answer
    // preview, and error detail (or explicit no-detail notice).
    let run_detail = rendered_detail_text(&mode, "kid-run", 120);
    let ans_detail = rendered_detail_text(&mode, "kid-ans", 120);
    let rep_detail = rendered_detail_text(&mode, "kid-rep", 120);
    let empty_detail = rendered_detail_text(&mode, "kid-empty", 120);
    let err_bare_detail = rendered_detail_text(&mode, "kid-err", 120);
    let err_detail = rendered_detail_text(&mode, "kid-err2", 120);
    let cancel_detail = rendered_detail_text(&mode, "kid-can", 120);

    assert!(
        run_detail.contains("running") && run_detail.contains("not settled"),
        "running detail: {run_detail:?}"
    );
    assert!(
        ans_detail.contains("answer ready")
            && ans_detail.contains("no explicit reply")
            && ans_detail.contains("verified 3 files"),
        "settled answer without reply detail: {ans_detail:?}"
    );
    assert!(
        rep_detail.contains("answer ready")
            && rep_detail.contains("explicit reply")
            && !rep_detail.contains("no explicit reply")
            && rep_detail.contains("verified 3 files"),
        "settled answer with reply detail: {rep_detail:?}"
    );
    assert!(
        empty_detail.contains("no answer") && empty_detail.contains("no explicit reply"),
        "settled empty detail: {empty_detail:?}"
    );
    assert!(
        err_bare_detail.contains("error") && err_bare_detail.contains("no error detail"),
        "bare error detail: {err_bare_detail:?}"
    );
    assert!(
        err_detail.contains("error") && err_detail.contains("provider 429 rate limit"),
        "detailed error detail: {err_detail:?}"
    );
    assert!(
        cancel_detail.contains("cancelled") && cancel_detail.contains("stopped by parent"),
        "cancelled detail: {cancel_detail:?}"
    );
}

/// Discussion #4268: a client-side wait timeout returning an unsettled running
/// snapshot is NOT a reported child failure, even if an error field is attached.
#[test]
fn unsettled_running_snapshot_is_never_classified_as_failure() {
    let mode = expanded_mode(vec![child_snapshot(
        "c-timeout",
        "kid-wait",
        "idle",
        &json!({
            "taskState": "running",
            "error": "wait deadline exceeded",
        }),
    )]);
    let row_text = rendered_row_text(&mode, "kid-wait", 120);
    let detail_text = rendered_detail_text(&mode, "kid-wait", 120);
    assert!(
        row_text.contains("running") && !row_text.contains("error"),
        "unsettled snapshot must stay running: {row_text:?}"
    );
    assert!(
        detail_text.contains("running")
            && detail_text.contains("not settled")
            && !detail_text.contains("error"),
        "unsettled detail must not claim child failure: {detail_text:?}"
    );
}

/// Explicit reply delivery is orthogonal to answer presence: a child can settle
/// empty with an explicit reply, or keep running after an explicit reply, and
/// `camelCase` daemon wire fields (`answerPreview`, `repliedSinceTask`,
/// `taskState`) classify identically to `snake_case` `RlmChildResult` fields.
#[test]
fn explicit_reply_and_camel_case_wire_fields_render_distinctly() {
    let mode = expanded_mode(vec![
        child_snapshot(
            "c-empty-rep",
            "kid-er",
            "idle",
            &json!({
                "taskState": "completed",
                "repliedSinceTask": true,
            }),
        ),
        child_snapshot(
            "c-camel-ans",
            "kid-ca",
            "idle",
            &json!({
                "taskState": "completed",
                "answerPreview": "all tests green",
                "repliedSinceTask": false,
            }),
        ),
        child_snapshot(
            "c-camel-err",
            "kid-ce",
            "idle",
            &json!({
                "taskState": "error",
            }),
        ),
    ]);

    let empty_reply_row = rendered_row_text(&mode, "kid-er", 120);
    assert!(
        empty_reply_row.contains("no answer") && empty_reply_row.contains("replied"),
        "settled empty + explicit reply: {empty_reply_row:?}"
    );
    let camel_answer_row = rendered_row_text(&mode, "kid-ca", 120);
    assert!(
        camel_answer_row.contains("answered") && !camel_answer_row.contains("replied"),
        "camelCase answerPreview without explicit reply: {camel_answer_row:?}"
    );
    let camel_answer_detail = rendered_detail_text(&mode, "kid-ca", 120);
    assert!(
        camel_answer_detail.contains("all tests green")
            && camel_answer_detail.contains("no explicit reply"),
        "camelCase detail: {camel_answer_detail:?}"
    );
    let camel_error_row = rendered_row_text(&mode, "kid-ce", 120);
    assert!(
        camel_error_row.contains("error"),
        "camelCase taskState=error row: {camel_error_row:?}"
    );
}

/// Direct children lifted into a scoped subagents view (`parent › subagents`)
/// have `RowKind::Agent` and must still render their distinct child states.
#[test]
fn scoped_subagents_view_renders_distinct_child_states() {
    let mut mode = scoped_mode(
        Some("p"),
        vec![
            roster_entry("p", "idle", &parent_summary("p")),
            child_snapshot(
                "c-ans",
                "kid-ans",
                "idle",
                &json!({
                    "taskState": "completed",
                    "answerPreview": "scoped result",
                    "repliedSinceTask": false,
                }),
            ),
            child_snapshot(
                "c-err",
                "kid-err",
                "idle",
                &json!({
                    "taskState": "error",
                }),
            ),
        ],
    );
    assert_eq!(mode.rows.len(), 2);
    assert_eq!(mode.rows[0].kind, RowKind::Agent);
    let (lines, _) = mode.render_frame(120, 36);
    let frame = lines.iter().map(flat).collect::<Vec<_>>().join("\n");
    assert!(
        frame.contains("kid-ans") && frame.contains("answered"),
        "scoped frame missing answered state:\n{frame}"
    );
    assert!(
        frame.contains("kid-err") && frame.contains("error"),
        "scoped frame missing error state:\n{frame}"
    );
}

/// Narrow panes drop the inline state tag cleanly before shifting the Model or
/// Cost/Age columns, and daemon control bytes in answer/error text are scrubbed.
#[test]
fn narrow_panes_keep_column_alignment_and_scrub_control_bytes() {
    let mut mode = expanded_mode(vec![child_snapshot(
        "c-ansi",
        "kid-ansi",
        "idle",
        &json!({
            "taskState": "error",
            "error": "boom\u{1b}[2J\u{7}\nnext",
        }),
    )]);
    let index = find_row_index(&mode, "kid-ansi");
    mode.rows[index].model = "mock-1".to_string();

    for width in [26, 36, 60, 120] {
        let layout = build_layout(&mode.rows, width);
        let text = flat(&mode.render_row(&mode.rows[index], &layout, width, false));
        assert!(
            str_width(&text) <= width,
            "row exceeded width {width}: {text:?}"
        );
        let model_at = text
            .find("mock-1")
            .map(|at| str_width(&text[..at]))
            .expect("model cell stays aligned");
        let heading_at = layout
            .legend
            .find("Model")
            .map(|at| str_width(&layout.legend[..at]))
            .expect("legend carries Model");
        assert_eq!(
            model_at, heading_at,
            "model column shifted at width {width}: {text:?}"
        );
    }

    let detail = rendered_detail_text(&mode, "kid-ansi", 120);
    assert!(
        !detail.contains('\u{1b}') && !detail.contains('\u{7}'),
        "control bytes leaked into detail: {detail:?}"
    );
    assert!(
        detail.contains("boom [2J next"),
        "scrubbed error detail missing: {detail:?}"
    );
}

/// Daemon summaries carry `repliedSinceTask` as a live runtime flag independent
/// of settlement; an idle child with only that flag must stay unclassified
/// rather than rendering as `no answer`.
#[test]
fn reply_flag_without_settlement_stays_unclassified_in_row_and_detail() {
    let mode = expanded_mode(vec![
        child_snapshot(
            "c-idle-unreplied",
            "kid-idle-no",
            "idle",
            &json!({ "repliedSinceTask": false }),
        ),
        child_snapshot(
            "c-idle-replied",
            "kid-idle-yes",
            "idle",
            &json!({ "repliedSinceTask": true }),
        ),
    ]);

    for title in ["kid-idle-no", "kid-idle-yes"] {
        let row_text = rendered_row_text(&mode, title, 120);
        let detail_text = rendered_detail_text(&mode, title, 120);
        assert!(
            !row_text.contains("no answer")
                && !row_text.contains("answered")
                && !row_text.contains("error")
                && !row_text.contains("cancelled"),
            "{title} without settlement must not render an outcome chip: {row_text:?}"
        );
        assert!(
            detail_text.is_empty(),
            "{title} without settlement must not fabricate a settled detail block: {detail_text:?}"
        );
    }
}

/// Real wire projection path: stamp a `ChildOutcomeSummary` onto a plain daemon
/// `SessionSummary` (the exact operation `AgentRoster` performs), merge it
/// through `summary_for_record`, and verify the agents-view row and detail block.
#[test]
fn stamped_child_outcome_flows_through_summary_for_record_into_rendered_row() {
    use pa_types::daemon::agent_roster::ChildOutcomeSummary;

    let mut summary = child_summary("c-real", "p", "kid-real");
    ChildOutcomeSummary {
        task_state: "completed".to_string(),
        replied_since_task: true,
        answer_preview: Some("real wire summary".to_string()),
        error: None,
    }
    .stamp_onto_summary(summary.as_object_mut().expect("summary object"));

    let records = crate::agents_view_state::reconcile_unified_sessions(
        &[roster_entry("c-real", "idle", &summary)],
        &[],
        None,
    );
    let merged = crate::agents_view_state::summary_for_record(&records[0]);
    let mode = expanded_mode(vec![roster_entry("c-real", "idle", &merged)]);
    let row_text = rendered_row_text(&mode, "kid-real", 120);
    let detail_text = rendered_detail_text(&mode, "kid-real", 120);
    assert!(
        row_text.contains("\u{2713}")
            && row_text.contains("answered")
            && row_text.contains("replied"),
        "projected row: {row_text:?}"
    );
    assert!(
        detail_text.contains("answer ready")
            && detail_text.contains("explicit reply")
            && detail_text.contains("real wire summary"),
        "projected detail: {detail_text:?}"
    );
}
